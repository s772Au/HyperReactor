# HyperReactor 巨石模块边界审计（第二阶段）

状态：只读审计交付；仅新增本文件，不修改生产代码、既有文档或开放 PR 占用的文件。

- 分析起始基线：main = 1cdec06b876570e4f2e3e31ef3594b4859ad9a7b（2026-12-30 22:10 +08 核对；当时 44 个开放 PR）。本文所有行号均以此基线为准。
- 交付分支 docs/phase2-module-boundaries 在交付前 fast-forward 到尾随的 origin/main：42158a9（#478 合并）→ 3a7eeb6（#482 合并）→ e64a8c7（#483 合并，2026-12-30 22:31 +08）。#482 合入了 host/mod.rs（+46/-3，净 +43 行）、host/llm.rs（+17/-5，净 +12 行）并新增 host/model_text.rs（+171 行；另改 round/示例/测试；`docs/RECOVERY.md` 仅由 #478/#483 修改），因此这两个文件在最新 main 上引用的行号会有位移；请优先按类型/函数名检索。#478、#483 只改 docs/RECOVERY.md 与 kernel/tests/recovery_process*.rs，不影响目标源码。
- 方法与范围：文本级静态扫描（剥离注释/字符串后统计花括号深度与条目区间）、crate::/super:: 导入、代码路径引用（不计注释/字符串）、gh pr list/pr view 文件占用。未运行 cargo 构建或测试；未使用或修改任何开放 PR 分支。仓库当前只有 kernel/Cargo.toml 一个 crate 清单，没有 workspace 级 Cargo 多 crate。

## 0. 结论摘要

1. 12 个目标文件（基线 1cdec06）共 50,178 行（2,139,369 字节，约 2.04 MiB），其中 host/mod.rs 8,663 行、host/testing.rs 5,457 行、history.rs 4,970 行、host/config.rs 4,447 行、host/preroll.rs 4,426 行、host/macro_host.rs 4,016 行、host/assembly.rs 3,625 行、host/llm.rs 3,013 行、host/device_bridge.rs 2,583 行、host/intents.rs 1,760 行、harness.rs 3,361 行、triggers.rs 3,857 行。
2. 最大的“生产代码/测试代码混合”点不是单元测试，而是 host/testing.rs：全文件无 #[cfg(test)] 门控，5,457 行全部进入正常库构建；其中 pub mod perf 占 4,707 行（L751-5457），是性能测量脚手架，并带一个 #[test]（L5128）。此外，生产 CLI 模块 audio_request_cli.rs（L20、L356）与 voice_query_cli.rs（L20、L471）无条件使用 host::testing::RecordingDevice，bin/hr-host.rs L35-38 无条件编译这两个模块并在 L3782、L3785 调用，所以“测试夹具”已经是默认二进制生产路径的依赖。
3. host/mod.rs 是单一写者 Host（88 个字段，14 个 sqlite 条件字段；Host 的 impl 共 104 个 pub fn；文件中 104 处 cfg(feature = sqlite) 标注），并同时承载调度器、语音信箱/线程安全网关、设备泵线程、候选源、模型/宏/归档入口、配置事件与大量请求内联逻辑；其自身单元测试只有 279 行（3 个 cfg(test) mod，6 个 #[test]），复杂度几乎全在生产代码中。
4. host/intents.rs 的 action-wire 纯映射（effect_of_action/action_wire/compact_text/scroll_of/key_code/button_name/allowed_action/lifecycle_verb，共 254 行）在 22:30:56 的审计快照中曾是唯一位于未占用文件、边界闭合、无状态、无持久化/计时影响的立即提取候选；该候选随后已由 PR #486（`refactor/intents-action-wire`，22:31:22 开放）实施：`kernel/src/host/intents.rs` 与新增 `kernel/src/host/intents/action_wire.rs` 现被 #486 占用，等待复核/合入，不要重复开 PR。
5. host/preroll.rs 在 22:24 前未被占用，但 22:25 新开的 #484（refactor(preroll): extract repeated late FrameMissing report，仅 preroll.rs）随后占用了它；纯几何/键/规格计算候选（约 350 行）仍需等 #484 合并或与作者协调。host/mod.rs 前置拆分候选 DevicePump（L555-738，约 184 行）必须等 #397/#201/#196 合并；testing::perf 拆分必须等 #248。
6. 存在多组模块级环：host/mod.rs ↔ host/config.rs、llm ↔ intents ↔ macro_host、host/mod.rs ↔ assembly/llm/preroll/device_bridge/harness、history ↔ harness ↔ triggers（history.rs L1474、3618、4145 调用 crate::harness::id；harness.rs L555 持有 Option<Mutex<history::Archive>>；harness.rs L25 导入 triggers；triggers.rs L1405 调用 crate::harness::id）等。因此当前不应把 Host、history、triggers 或 harness 直接拆成独立 Cargo crate；应先从单文件内的无环纯计算/协议/测试边界开始。

## 1. 范围、基线、方法与计数口径

- 目标文件（12 个）：kernel/src/host/mod.rs、kernel/src/host/testing.rs、kernel/src/history.rs、kernel/src/host/config.rs、kernel/src/host/preroll.rs；抽查 kernel/src/host/assembly.rs、host/llm.rs、host/macro_host.rs、host/intents.rs、host/device_bridge.rs、kernel/src/harness.rs、kernel/src/triggers.rs。
- 扫描内容：顶层与嵌套 mod 树、每个 item 的行区间、fn 可见性、#[cfg(test)] 与 #[test] 数、测试 mod 行数、测试函数数（含 helper）、Mutex/RwLock/Arc/OnceLock/Atomic/thread/mpsc/channel/Condvar/JoinHandle/Weak 等状态点、use crate/super 与 crate::X / super::X 引用根、跨 kernel/src、kernel/tests、kernel/examples 的代码化逆向引用计数。
- 逆向引用计数口径：先剥离注释和字符串，再按一组符号/模块名正则匹配（例如 Host、HostDeps、Clock、StopHandle、RecordingDevice、HostConfig、PreRoll、ModelRound、DeviceBridge、Harness、Trigger 等）；同一行多词命中会重复计数，只用于衡量量级和排序，不能当作精确调用点数。tools/testing.rs 的 scene 等宽泛词已尽量用 module:: 路径或更具体符号替代。
- 未发现既有依赖图或自动架构扫描脚本；本次以文本扫描替代。dev-dependencies 为空，所以集成测试直接链接普通库，这解释了若干 doc(hidden) 测试钩子为何存在于生产构建。

## 2. 开放 PR 占用与审计期间变化

### 2.1 初始快照（2026-12-30 22:10-22:12 +08）

- main = 1cdec06b876570e4f2e3e31ef3594b4859ad9a7b；开放 PR 44 个；gh pr view 逐个取得文件列表。
- 仓库没有 docs/architecture 目录；仅有既有的 docs/ARCHITECTURE.md（大写、单文件，20,206 字节）。本文件不触碰它。

### 2.2 审计期间 main / 占用变动（重要）

| 时间（+08，近似） | 事件 | main | 开放 PR 数 |
|---|---|---|---|
| 22:10 | 初始 fetch/占用采集 | 1cdec06 | 44 |
| 22:23 | #478 合入（仅 docs/RECOVERY.md、tests/recovery_process*） | 42158a9 | 47（新开 #479 #480 #482 #483） |
| 22:24-22:25 | #482 合入（新增 host/model_text.rs；改 host/mod.rs、host/llm.rs、host/round.rs、tests/host_llm.rs、tests/notice_tests/handoff.rs、examples/duplex_intent、research/duplex/intent）；#484、#485 新开 | 3a7eeb6 | 48（最终快照含 #484） |
| 22:30 | 最终占用快照（48 PR，见下）与 #484 文件确认 | 3a7eeb6 | 48 |
| 22:31 | #483 合入（仅 docs/RECOVERY.md、tests/recovery_process*）并 ff 交付分支 | e64a8c7 | —（未再逐一重抓文件） |

- 因 #482 合并，host/mod.rs 与 host/llm.rs 的占用从 4 个 PR 降为 3 个/2 个 PR；该合并同时改变了这两个目标文件的行号布局（mod.rs +46/-3 净 +43、llm.rs +17/-5 净 +12、新文件 host/model_text.rs +171；行号位移非均匀），并新增了 host/model_text.rs 这一新的可提取边界（未在本轮深审，建议下一阶段补审）。
- #484（22:25 新开，head d4348087，branch maint/preroll-small-dedup-20261230）只改 kernel/src/host/preroll.rs，正文说明 +18/-26 行、抽取 gc/poll 两处相同的 late FrameMissing 事件发射为私有 helper，事件语义不变。它不影响 intents.rs，但使 preroll.rs 候选 B 从“立即执行”转为“协调/等待”。
- #485（22:26 新开，head 65f0b118）改 host/any_lifecycle.rs、operator.rs、targets.rs，不改目标文件，但说明小维护 PR 正在快速消耗/释放未占用文件，下一步 PR 动工前必须重新抓取占用。
- 复核期间（22:31:22 起）新开 PR #486，直接实施候选 A：改 kernel/src/host/intents.rs 并新增 kernel/src/host/intents/action_wire.rs；此后 intents.rs 不再“未占用”，第 1 步由“立即执行”改为“等待 #486 复核/合入”。

### 2.3 目标文件占用矩阵（初始 44 PR → 22:30 的 48 PR 最终快照）

| 目标文件 | 22:10 占用 | 22:30 占用 | 说明 |
|---|---|---|---|
| kernel/src/host/mod.rs | #397 #201 #196 | #397 #201 #196（#482 已合并） | 3 个开放 PR 同时占用；#482 合并后又新增 host/model_text.rs |
| kernel/src/host/testing.rs | #248 | #248 | #248 是 28 文件 Linux 可移植性合并分支的一部分 |
| kernel/src/history.rs | #452 #444 | #452 #444 | #452 archive ACL edit-branch descendants；#444 nine-column grant row decoder |
| kernel/src/host/config.rs | #417 #267 | #417 #267 | 两个 PR 都改 config.rs 与 transport 文件 |
| kernel/src/host/preroll.rs | 未占用 | #484 | 22:25 起被 #484 占用 |
| kernel/src/host/assembly.rs | #457 | #457 | #457 移除死代码 allow 与 test-only wrapper（同时改 prompt.rs） |
| kernel/src/host/llm.rs | #297 | #297（#482 已合并） | #297 同时改 obs/bus.rs、pool.rs |
| kernel/src/host/macro_host.rs | #196 | #196 | 与 host/mod.rs 同一 PR |
| kernel/src/host/intents.rs | 未占用 | 未占用 | 截至 22:30 仍无任何开放 PR 改它 |
| kernel/src/host/device_bridge.rs | #276 | #276 | #276 标题含 stack-formatted key_name（改 key_name 语义需协调） |
| kernel/src/harness.rs | #477 | #477 | #477 同时改 operator.rs |
| kernel/src/triggers.rs | #276 | #276 | 与 device_bridge 同一 PR |
| docs/architecture/MODULE-BOUNDARIES.md（本文件） | 未占用 | 未占用 | 新增文件 |
| scripts/architecture_baseline.py | 未占用 | 未占用 | 可能由 phase2-baseline 生产，本任务未创建 |

初始 44 个开放 PR 中改到 kernel/src 的还有（非目标文件，但会影响相邻协作）：#476/#466 host/goals/ledger.rs 与 checkpoint/archive_host 等；#473/#465 host/trace.rs、obs、security；#456 obs/projection|report|mod；#455 contract/manage.rs；#461 request_cache.rs；#462 macros/step_host.rs；#360 macros/validate + contract/delta；#359 host/goals/canonical + macros/grant；#352 adapter/base64 + sql_source；#351 macros/def + macros/run；#297 obs/bus + pool；#248 adapter/mod、adapter/file_url、managed.rs、routing.rs、lib.rs、bin/hr-host.rs；#417/#267 transport/* 与 bin/hr-host.rs、host/config.rs；#196 host/program.rs、program/tools.rs、targets.rs、tools.rs、tools/guarded.rs；#201 host/program.rs、host/mod.rs；#444/#452 history.rs；#201/#397/#482 host/mod.rs。

## 3. 目标文件逐项分析

以下每节先给事实，再给职责/类型/状态/依赖/调用面/环。所有行号来自 1cdec06（#482 合并只位移 mod.rs 与 llm.rs）。

### 3.1 kernel/src/host/mod.rs（8,663 行，395,003 字节；占用 #397 #201 #196）

事实：298 个 fn（含嵌套/方法，其中 104 个位于两个 impl Host 块内且为 pub）；154 个带可见性的 fn；88 个 Host 字段（14 个带 #[cfg(feature = sqlite)]）；全文 104 处 cfg(feature = sqlite)；3 个 cfg(test) mod（L8377-8469 pump_order_stress、L8475-8611 evidence_key_tests、L8615-8663 evidence_precompute_tests），共 279 行、6 个 #[test]、13 个测试 fn（含 helper）。状态 token 计数（原文出现次数）：Mutex 16、Arc< 27、OnceLock 5、thread:: 5、Atomic 19、mpsc 7、channel( 1、Weak< 1、JoinHandle 1。

职责清单（按行区间）：
- L1-38：模块职责文档、28 个生产子模块声明（26 个 pub + 私有 guards、unique_json），覆盖调度、设备桥、预卷、程序/宏、归档、LLM、观测、语音/视图、testing 等。
- L40-73：导入 crate 与子模块（config、device_bridge、llm、preroll、program、round、scene）以及 foldhash/serde_json/std 同步原语。
- L76-143：跨帧证据指纹 ImageEvidenceKey/ImageEvidenceStamp/UsedImageEvidence；foldhash 双 64-bit + URL 长度指纹；evidence_hash_states 使用函数内 static OnceLock<[FoldHashState;2]>（L132-135）；cfg(test) evidence_fingerprint（L115-125）。
- L150-210：Clock trait、MonotonicClock、ManualClock（AtomicU64，L182）。
- L212-272：StopHandle 包装 DeadlineWait（wait.rs），负责 wake/stop/generation/wait。
- L276-430：语音控制面跨线程入口——VoiceSendError、VoiceSubmission（含 mpsc::Receiver<VoiceAck>，L294）、VoiceControlShared（AtomicBool stop_latched + Mutex<Option<VecDeque<VoiceMail>>> + StopHandle wake，L302-308）、VoiceInbox（Host 首字段，Drop 关闭信箱释放等待回执）、VoiceControlHandle（submit/submit_with_ack/send/request_stop/stop/wake，L345-404）、VOICE_MAILBOX_CAPACITY=64。
- L433-495：调度重试常量、root_read_op、program 输出上限与 ProgramTextState/ProgramOutput。
- L503-547：Deferred、HostDeps（device/output/model/bus/programs/runners/clock 七项，L515-531）。
- L555-738：DevicePump 独立设备轮询线程（L557-574 字段；poll_device_into_queue L580-595；impl L597-732；Drop L734-738）。
- L749-930：sqlite ArchiveAcl 条目、RewindCursor、候选源 CandidateFeedStats/CandidateSceneKey/ToolFeedIssuer/ToolFeedAccess/PendingCandidateRequest/CandidateFeed、SqlChangeWait、BudgetFields/AppliedBudget。
- L931-1162：Host 结构体（88 字段），注释明确字段顺序承担 Drop 语义：voice_inbox 必须最先（L932-934）。
- L1164-7123：impl Host 主体；L7184-8236：impl Host 第二部分。
  - L1165-1562 构造（new/try_new，包含设备泵启动 L1303-1314、语音信箱初始化等）。
  - L1568-2119 工具/访问器/绑定/工具流；L2121-2553 注册、预算与 renewal；L2557-3951 sqlite 归档、SQL registry、ACL、压缩授权与恢复（大量 cfg sqlite）；L3884-4252 轮次生命周期、poll_device、deliver、语音结算（L4319-4918）与 estop；L4920-5940 step/step_inner、准入、scheduler、drive；L5951-6273 next_wake_us/scheduler_deadline/wake/run/shutdown；L6278-7122 工具观测、场景变化、候选源、publish_program_candidates；L7184-8236 deliver_prepared、符号刷新、tick/event 通知、dispatch、队列/retry、config events。
- L7125-7182：translate_vision_candidate 等自由函数；L8246-8373：feed/sample/tool trigger 配置辅助自由函数。
- L8376-8663：测试（pump 顺序压力、证据键、证据预计算）；L8615-8663 测试还使用 host::testing::RecordingDevice、perf::model_trigger、transport::testing::ScriptedTransport（L8618-8620）。

公开/私有类型：pub Host、HostDeps、DevicePump、StopHandle、Clock、MonotonicClock、ManualClock、VoiceSubmission、VoiceSendError、VoiceControlHandle、CandidateFeedStats、ADAPTER_CANDIDATE_NAMESPACE；pub(crate) ImageEvidenceKey/Stamp/UsedImageEvidence、VoiceControlShared、ProgramTextState、ProgramOutput、MAX_PROGRAM_OUTPUT_*；私有 VoiceMail/VoiceInbox/VoiceRetry/ActiveVoice/VoiceAttempt/Deferred/DevicePump 字段、ArchiveAcl*、RewindCursor、CandidateSceneKey 等。

状态与共享可变状态：
- Host.voice_inbox 是 Arc<VoiceControlShared>（原子 Stop 锁存 + 有界 Mutex 信箱 + StopHandle）；Host.pump 是 DevicePump（线程、同步通道、Arc<Mutex<VecDeque<DeviceMessage>>>、poll_lock、last_poll_now）；Host.audit_index 为 Option<Arc<Mutex<AuditIndex>>>（L1009）；Host.frames/guard_runtime/payload_budget 为 Arc；image_url_calls 为 AtomicUsize（L1094）；其余为 Host 独占的同步集合/状态机（rounds、bridge、preroll、scene、candidate_feed、vision、change_watch、tools、macros、views、voice_state 等）以及 14 个 sqlite 字段（archive、archive_waiting、archive_grants、archive_owned、archive_prefix_reads、archive_acl、archive_acl_epoch、compaction_plans、compaction_authorized、archive_last_recovery、sql_changes、sql_change_wait、sql_signal_seq、sql_registry）。
- 线程/通道只出现在 DevicePump（hr-device-pump 线程，L622-647；kick mpsc::channel，L615）和 VoiceControl 回执 sync_channel(1)（L368）；其余锁均为进程内同步。
- OnceLock 静态只用于 foldhash 种子（L133）。方法内另有 std::sync::Weak（如 SqlChangeWait.configs，L908）。

依赖：
- crate 根（导入 + 路径引用）：QueuedConfigEvent、Rights、Ring、Slot、State、Turn、adapter、archive_host、budget、checkpoint、content_class、contract、harness、history、host、macros、media、obs、pool、prompt、roi、signals、sql_source、targets、timing、tools、transport、triggers、voice；外部 foldhash、serde_json、std。没有外部网络/I/O crate 直接导入。
- 子模块关系密集：直接持有 Harness、HostConfig、DeviceBridge、PreRoll、RoundTable、SceneState、EventBus、ProgramRegistry、FrameStore、ToolState、CandidateFeed、VisionFeed、ChangeWatch、MacroRunner、ViewStore、VoiceState、CheckpointStore 等，Host 是几乎所有 host 子模块的状态容器。

被调用面/逆向依赖（代码化匹配，223 个文件、2,135 处命中：kernel/src 45、kernel/tests 162、kernel/examples 16）：
- 前列：tests/host_llm.rs 65、tests/verify_resident.rs 62、tests/host_loop.rs 47、src/host/llm.rs 43、tests/macros.rs 41、src/bin/hr-host.rs 40、tests/voice_control.rs 40、src/host/program.rs 38、tests/candidate_source.rs 37、tests/host_recovery.rs 35、tests/trigger_wiring.rs 33、tests/host_program.rs 32。
- 这说明 Host 的公开面（文件中 154 个带可见性 fn；两个 impl Host 块内 pub fn 为 104 个）被大量集成测试直接固化为契约；任何 Host 字段/方法移动都牵动 223 个文件。

环与逆依赖关系：
- host/mod.rs → config（L18 mod、L56 use config::HostConfig）且 config → host（config.rs L2623 crate::host::tracking、L3492 测试用 Host；config.rs L2278 调用 super::intents::effect_of_action，而 host/mod.rs L2135 也调用 intents::effect_of_action）。
- host/mod.rs ↔ llm（L58 use llm::ModelRound，L1060 llm_rounds: Vec<ModelRound>；llm.rs L21 导入 Host 并在 pump/commit 中修改 Host；llm.rs L20-29 与 intents 互导）。
- host/mod.rs ↔ assembly（L60 use program 等；L1068 prepared、L1071 suffix_cache、L1077 budget_cache；assembly.rs L19 use super::{Host, ImageEvidenceKey, ...}）。
- host/mod.rs ↔ intents（L22 mod intents，L2135 调 effect_of_action；intents.rs L19-23 use Host、llm 类型）、↔ macro_host（L24、L1102-1104；macro_host.rs L11 导入 Host 并在 L265-294 为 Host 实现方法）、↔ preroll（L1005 Host.preroll；preroll.rs L1104 依赖 super::StopHandle）、↔ device_bridge（L1004；device_bridge.rs 依赖 super::round::RoundState、super::recovery::hc）、↔ harness（L936 Host.harness；harness.rs 与 history/triggers 成环）、↔ archive_host/history（sqlite 字段与大量方法）。
- 无直接外部反向依赖可绕过 Host；这是后续拆分必须保留 Host 为单一写者与组合根的原因。

### 3.2 kernel/src/host/testing.rs（5,457 行，214,078 字节；占用 #248）

事实：0 个 cfg(test) 条目或 mod；只有 1 个 #[test]（L5128，位于 pub mod perf 内部的 cross_process 相关测试）；164 个 fn（顶层 2、perf 内 162），110 个带可见性的 fn；状态 token 原文计数：Mutex 36、Arc< 37、thread:: 28、Atomic 10、channel( 5、JoinHandle 1。无 dev-dependencies；lib.rs 另有同名根模块 pub mod testing（kernel/src/testing.rs），与本文件不是同一个模块。

职责清单：
- L1-19：模块文档宣称是“Host test facilities”，不接触浏览器/网络/模型；导入 adapter、host::device_bridge::OutputSink、media::frame::StoredFrame、roi::Roi、std Mutex。
- L22-36：scene 默认场景；L40-70 ActScript；L73-111 Held/State 脚本设备内部状态。
- L115-117 RecordingDevice { state: Mutex<State> }；impl L119-341（new/script/hold/answer/set_scene/候选/capture 等）、L343-483（应答处理）、L485-584（Device trait 的 send/poll/cancel/estop/caps）。
- L589-661 SyntheticFrames（确定像素帧；sequence/clock/scene/step）；L665-691 pixels；L695-731 RecordingOutput（spoken/displayed 各一个 Mutex<Vec<String>>，L696-697）。
- L751-5457：pub mod perf（4,707 行，占本文件 86.3%）。子块：统计 Stats/Row/StageRow/Completion/LoadSample/Section/Options（L800-1016）；Probe（origin Instant + AtomicBool + Mutex<Vec<u64>>，L1022-1060）与 ProbeClock（L1066-1080）；FrameSource（L1087-1121）；TimedDevice（probe + Arc<dyn Device> + sends Arc<Mutex<Vec<SendLog>>> + polls Mutex<ActPolls> + inbox Mutex<VecDeque<DeviceMessage>> + next_ticket AtomicU64，L1143-1152；impl L1154-1332）；TimedTransport（L1372-1379；impl L1381-1585）；程序/工具夹具（L1593-2086）；RoundTrace/Analysis（L2094-2444）；m1-m7/stress/stages/overhead/cross_process/run_all 测量段（L2451-5446）；timed_section（L5450-5456）。
- perf 内有 feature 分支：browser-host（L1854/1861/4221/4263）、windows（L1993/2015）；cross_process 会启动真实浏览器适配器进程与线程（std::process::Stdio，L787；Saturator L2023-2059；thread:: 出现 28 次）。

类型与可见性：pub scene、ActScript、RecordingDevice、SyntheticFrames、RecordingOutput、pixels；perf 下 pub Stats、Row、StageRow、Completion、LoadSample、Section、Options、Probe、ProbeClock、FrameSource、SendLog、TimedDevice、TimedStep、RequestLog、EventLog、TimedTransport、Saturator、RoundTrace、Analysis 等及大量 pub fn（open_policy、noop_registry、model_trigger、preroll_feed、drive_until、run_all 等）。所有服务测试的 fixture 全部是 pub，没有 cfg(test) 门控。

共享状态：RecordingDevice 用 Mutex<State>；RecordingOutput 用两个 Mutex<Vec<String>>；perf Probe 用 AtomicBool + Mutex<Vec<u64>>；TimedDevice/TimedTransport 持 Arc<Mutex<...>>、Mutex、AtomicU64、通道；Saturator 与 cross_process 起线程。主库常规构建默认包含这些代码，但只有显式调用 perf 时才会起线程/进程。

依赖：文件顶层只有 std 与 crate::{adapter, host::device_bridge::OutputSink, media::frame::StoredFrame, roi::Roi}；perf 在 L752-784 引入 crate::{Decision, Handle, Kernel, Rights, Ring, adapter::{...}, contract::{TriggerConfig, config::{...}}, entries::{Access, Builtin, Entry}, host::{Clock, Host, HostDeps, assembly::{...}, config::HostConfig, program::{...}}, media::frame::StoredFrame, obs::{...}, programs::{...}, prompt::{...}, roi::Roi, security::{...}, timing::Window, tools::{...}, transport::{...}, triggers::Event} 以及 std::process::Stdio、thread、sync、time。

被调用面/逆向依赖（179 个文件、1,524 处命中：src 10、tests 154、examples 15）：
- 前列：tests/host_llm.rs 61、tests/verify_stream.rs 52、tests/host_program.rs 47、tests/host_recovery.rs 31、tests/perf_host_path.rs 30、tests/candidate_source.rs 27、tests/host_bridge.rs 24、tests/host_tools.rs 24、tests/direct_macro.rs 23、tests/verify_resident.rs 23、tests/audit_effect_ledger.rs 22、tests/w6_context.rs 22。
- kernel/src 内 10 个引用文件：bin/hr-host.rs（L36-38 编译 audio_request_cli/voice_query_cli；L1056、L2195、L2866、L3202 多在测试模块内，但 L36-38 与 L3782/L3785 的调用是生产入口）、audio_request_cli.rs（L20 use testing::RecordingDevice、L29 transport::testing::{ScriptedTransport,Step}、L356 RecordingDevice::default() 作为正式 audio-request 离线模式的设备）、voice_query_cli.rs（L20、L26、L471 同样用于正式 voice-query 离线模式）、host/any_lifecycle.rs（L388，位于 #[cfg(test)] mod capacity_host_tests，L385 起）、host/assembly.rs（L3549 附近为测试模块）、host/intents.rs（L1457 为 tests 模块）、host/mod.rs（L8618-8620 为测试模块）、host/program.rs（L2936 为测试）、host/config.rs（L3492 为测试）、host/preroll.rs（L2540 仅注释）。
- examples：bench_host.rs L15、scoped_desktop.rs L14（testing::perf::{...}）、av_decision/main.rs L17、duplex_intent/main.rs L9、macro_demo.rs L13、w45_wall_clock.rs L27、motion_sensor/main.rs L17。
- 关键证据：production 依赖链 bin/hr-host.rs（L36-38、L3782、L3785）→ audio_request_cli.rs（L20、L356）与 voice_query_cli.rs（L20、L471）→ host::testing::RecordingDevice；因此不能简单把整个 testing.rs 标 #[cfg(test)]，否则默认 hr-host 二进制编不过。

环：testing.rs 不作为被依赖的生产逻辑核心，但 perf 内 use crate::host::{...} 拉入 Host/assembly/config/program，与所有 core 模块构成“从测试脚手架到生产”的单向依赖；本身不参与生产环。

### 3.3 kernel/src/history.rs（4,970 行，201,051 字节；占用 #452 #444；lib.rs L16-17 #[cfg(feature = sqlite)] pub mod history）

事实：204 个 fn；113 个带可见性的 fn；9 enum、27 struct、30 impl、5 type、25 顶层 fn、9 const、2 static；2 个 cfg(test) mod（phase9_exact_comparator_tests L4748-4787、encode_memo_tests L4790-4970），共 221 行、6 个 #[test]、11 个测试 fn（含 helper）。状态 token 原文计数：Mutex 14、Arc< 22、OnceLock 3、thread:: 2、Atomic 4、mpsc 4、channel( 1、Condvar 5、Weak< 1、JoinHandle 1；外部 crate：rusqlite（cfg sqlite 内）、serde、serde_json、std。

职责清单：
- L1-49：导入、Error/Result、模块重导出。
- L53-161：Op（Keep/Delete/Edit 等）与 edit_text/splice 文本编辑、item_label 修订与拼接、pub use ContentClass（L163）。
- L169-318：Principal（L169-224）、Verb、Scope、Grant、GrantRow/decode_grant、Clock、wall_clock。
- L320-465：SCHEMA 常量（含迁移）与 migrate。
- L467-524：Archive 结构体（L467-492）与 PendingReads（OnceLock<Mutex<HashMap<i64,String>>>，L495-524）。
- L530-700：撤销 sidecar 日志常量/静态锁（REVOCATION_JOURNAL_LOCK Mutex L534、REVOCATION_JOURNAL_TMP AtomicU64 L535）、revocation_journal_path、archive_key_hex、RevocationJournalEntry/File、PendingGrantRevocation、encode/encode_serialized、serialization_exact。
- L705-789：EncodeMemo（MRU 序列化缓存，L714-750）、segment_memo/segment；HOST_ARCHIVE_PAGE_SIZE_KIB。
- L800-1773：impl Archive 第一块：open/open_host/open_with_pragmas/open_temporary、limit_pages（L866-869，doc(hidden) 生产测试钩子）、with_cleanup、share_read_failures、mark_failed_read_revoke、grant_row、grant 撤销日志读写/合并/删除、pending_grant_revocations、revoke_grant_transaction/revoke_grant_with_intent、set_clock、save/save_batch、load、edit/edit_field/edit_as/edit_field_as、project_context/project_visible。
- L1776-2723：impl Archive 第二块：节点行/谱系/locate/find_at/find_write、authorize/authority_text、publish（发布时执行 ACL 和标签）、grant/grant_paths/resolve_grant_scope/grant_with_fields_text、revoke_grant/grants_of/live_grants_of/all_live_grants、label/label_content/content_label_audit、label_item/item_content_label_audit/item_label_evidence*/item_label_vector、cover/authorized/digest/key。
- L2728-3254：NodeInfo/ContentLabelAudit/ItemLabelAudit/NodeTrace；impl Archive 第三块（node_of_point、content_provenance、durable_node_max、node、trace_node、chain、may_read/may_edit、load_for/select/select_as/project）；validate_pairs；impl Archive（L2993-3151）；limited_select（L3153-3254）。
- L3259-3519：Writer 异步写入层：WriterNotifier（L3259）、WRITER_BATCH=32、WriterQueue(Weak<(Mutex<Progress>, Condvar)>)（L3271）、Writer（L3294-3306：SyncSender、JoinHandle、progress Arc<(Mutex,Condvar)>、notifier Arc<Mutex<Option<WriterNotifier>>>）、Progress、Writer impl 启动写线程与批提交（L3317-3499）、Stopped 守卫。
- L3523-3734：SqlProgram（L3523-3535，impl L3537-3676）与 live SQL：SqlId/SqlVersion、LIVE_SCHEMA、open_live/lift/evaluate/ring_code/describe。
- L3749-4210：TriggerRef、Owner/Access/Acl/allowed、Reject、Consumer、Limits、SqlRead/SqlState/SqlStatus、Pending/Live、node_of。
- L4215-4745：SqlRegistry（L4215-4221）及 impl（注册/撤销/重绑/查询/变更检测等）。
- L4748-4970：测试（精确序列化比较器、EncodeMemo）。

公开/私有类型：公开类型包括 Error、Op、Principal、Verb、Scope、Grant、GrantRow（type）、Clock、Archive、PendingGrantRevocation、HOST_ARCHIVE_PAGE_SIZE_KIB、NodeInfo/ContentLabelAudit/ItemLabelAudit/NodeTrace、WriterNotifier、Writer、SqlProgram、TriggerRef、Owner、Access、Acl、Reject、Consumer、Limits、SqlRead、SqlState、SqlStatus、SqlRegistry；私有：PendingReads、Authority、EncodeMemo、RevocationJournalEntry/File、WriterQueue、Progress、Stopped、Pending、Live 等。ContentClass 经 L163 pub use 重导出。

状态与共享可变状态：
- Archive 字段（L467-492）：db: rusqlite::Connection、pending_reads: Arc<PendingReads>（共享失败撤销）、key [u8;16]、session String、clock、journal Option<PathBuf>（sidecar .revocations）、_cleanup Option<Arc<dyn Any+Send+Sync>>（临时库清理守卫）、encode_memo EncodeMemo。单连接单写者，但读连接可通过 Arc<PendingReads> 共享失败撤销集合（OnceLock<Mutex<HashMap>>）。
- 静态：REVOCATION_JOURNAL_LOCK 全局 Mutex、REVOCATION_JOURNAL_TMP AtomicU64 临时文件名计数器。
- Writer（L3294-3306）：有界 mpsc::sync_channel、后台写线程 JoinHandle、Arc<(Mutex<Progress>, Condvar)> 进度、Arc<Mutex<Option<WriterNotifier>>> 回调槽（避免持 progress 锁调用 notifier，L3301-3305）；WriterQueue 用 Weak 标识队列且不延长写线程寿命（L3267-3271）。
- SqlRegistry 为纯同步状态（kernel id、Acl、Limits、Vec<Live>、next_id），无锁无线程。

依赖：
- 外部：rusqlite、serde、serde_json、std。crate 根：Handle、Kernel、Rights、State、Turn、checkpoint、content_class、harness、native、prompt、triggers；super::serialization_exact（测试）。
- 逆向依赖（95 个文件、902 处命中：src 22、tests 69、examples 4）：archive_host.rs 88、tests/macros.rs 53、src/contract/perm.rs 52、src/host/mod.rs 48、src/harness.rs 40、tests/context_acl.rs 35、tests/w6_context.rs 31、src/sql_source.rs 29、src/macros/grant.rs 28、tests/recovery_macro_workflow.rs 27、tests/contract_manage.rs 25、tests/content_classes.rs 23。
- 环：history ↔ harness（history.rs L1474、L3618、L4145 调 crate::harness::id；harness.rs L555 History.archive: Option<Mutex<history::Archive>>，L959-988 archive/archive_mut/set_archive）；history → triggers（history.rs L3665、L4673 匹配 crate::triggers::Target::Program/Function；triggers.rs 不引用 history，L606 的 RegisterError::Archive(String) 载荷是 String，由 host/mod.rs:2193 构造）；history → checkpoint/prompt/content_class；archive_host → history（88 处）。

测试与测试钩子：2 个 cfg(test) mod 在文件末尾，通过 super 访问生产代码；Archive::limit_pages（L865-869）doc(hidden) pub 用于测试强制 SQLITE_FULL；encode_memo 测试依赖生产序列化函数 serialization_exact。没有线程/锁的单元测试；外部测试 69 个文件依赖其公共 API（context_acl、w6_context、macros 等）。

### 3.4 kernel/src/host/config.rs（4,447 行，215,605 字节；占用 #417 #267）

事实：128 个 fn；21 个带可见性的 fn；45 struct、12 enum、30 impl、23 顶层 fn、10 const、1 static；1 个 cfg(test) mod（tests，L3486-4430，945 行）、40 个 #[test]、42 个测试 fn（含 2 helper）。状态 token 原文计数：Arc< 1、其余 Mutex/RwLock/OnceLock/Atomic/thread/channel 为 0；外部 crate：serde、serde_json、std；static FIELDS（L1419-1576，生产构建中的字段文档表）。

职责清单：
- L1-59：文档/导入/常量（MAX_SLOTS、MIN_ROTATE_BYTES、DEFAULT_JSONL_FILE、TRUSTED_PROGRAMS）。
- L64-118：HostConfig（23 个顶层字段：clock、concurrency、device、model、model_routes、archive、programs、sql_programs、preroll、capture、tools、tracking、symbols、triggers、observability、audit、checkpoint、recovery、panel、security、budget、notices、voice）；serde(default, deny_unknown_fields)。
- L137-1199：各 section 类型与默认 impl：ArchiveConfig/ArchiveMode、Clock/Concurrency/Admission、Device/DeviceKind、ModelConfig/HttpModelConfig/ScriptModelConfig、ProgramsConfig/SqlProgramsConfig/RelayGrant/ManagedConfig/ManagedSubmission/Entry、TrustLevel、PreRollConfig、CaptureConfig、ChangeWatchConfig、ToolsConfig、Vision*、CandidateRoi/CandidateFeedConfig、Tracking*、Symbol/Panel/Observability/AuditJournal/AuditQuery、Checkpoint/Recovery/Security/Budget/ExecutionMode、TriggerHostFields、RootGrant；RESERVED_ENV、HOST_TRIGGER_KEYS、RIGHT_NAMES。
- L1134-1394：ConfigError、KeySource、HostModelRoute、ResolvedModel、ResolvedPrograms、PlannedTrigger、PlannedGrant、Resolved、Kind。
- L1398-1576：FieldDoc、FIELDS 静态表（字段文档/形状描述）、FieldDoc::fn。
- L1578-1858：field_doc/has_children/canonical/json_kind/check_shape/section/check_contract/kernel_ring/instance_id/anchor_shaped/grant_rights/check_program_entry/is_identifier/resolve_name/is_loopback_host/check_endpoint。
- L1861-1875：Draft、parse_config_document。
- L1877-3483：impl HostConfig：load/check_file/check/check_at_start/check_with_clock L1877-1930；from_json_str/from_value/from_cleaned L1934-2042；tool_slots/resolve L2045-2133；check_voice L2138-2159；standalone_archive_check/check_archive/check_kernel/check_capture_change/check_symbols/check_device/check_model/check_programs/check_tracking/check_tools/check_panel/check_observability/check_audit/check_checkpoint/check_budget L2164-2843；model_limits L2847-2854；plan_triggers L2856-3482（把 triggers/host 字段解析为 PlannedTrigger/PlannedGrant/Resolved）。
- L3486-4430：cfg(test) mod tests（945 行，21.2%；40 个 #[test]：配置形状/默认/校验/resolve/plan）。
- L4432-4447：impl HostConfig::checkpoint_startup_path。

公开/私有类型：几乎所有 section 类型 pub；私有 draft/helper（default_*、Draft、field_doc 等）；pub static FIELDS（文档表暴露在公共 API 中，被 check_shape/check_contract 使用）；HostConfig 本身是二进制与库的主要外部配置格式（serde JSON，字段/别名如 kernel/obs、deny_unknown_fields，任何移动都必须保持 serde 形状/别名/默认完全一致）。

状态与共享可变状态：无共享可变状态（无 Mutex/OnceLock/Atomic/thread/通道）；唯一 static 是不可变 FIELDS 表。config 本质上是“schema 类型 + 默认值 + 校验/解析/计划”混合的大纯模块，但验证函数通过 super::intents、host::tracking、voice 常量等与其他模块耦合。

依赖：外部 serde/serde_json/std；crate 根 adapter、contract、entries、host、programs、sql_source、tools、transport、voice；super intents、notices、unique_json；host::tracking（L2623）、voice 常量（L2139）。逆向依赖（97 个文件、594 处命中：src 12、tests 71、examples 14）：tests/w6_context.rs 106、tests/host_llm.rs 63、tests/change_watch.rs 34、src/bin/hr-host.rs 15、tests/host_process.rs 14、tests/verify_video.rs 14、tests/candidate_source.rs 13、src/host/mod.rs 10、tests/host_program.rs 10。config 的公开配置字段被 71 个测试文件与 CLI 直接构造/断言，任何字段重命名/移动都会引起大量测试/示例改动。

环：host/mod.rs ↔ config（host 读取/解析 HostConfig；config 的 check 调 super::intents::effect_of_action（config.rs L2278）与 host::tracking（L2623），测试引 Host L3492）；config 与 contract::config（BlockSpec 等）是高频耦合类型；config → host::notices（L20 super::notices::NoticeConfig）。

测试与测试钩子：唯一测试 mod 945 行；没有 doc(hidden) 测试钩子；生产静态 FIELDS 承担文档/形状自检（约 158 行）——可考虑后续作为“schema/文档表”纯数据提取，但当前被 #417/#267 占用。

### 3.5 kernel/src/host/preroll.rs（4,426 行，179,803 字节；22:30 快照占用 #484）

事实：122 个 fn；47 个带可见性的 fn；18 struct、8 impl、34 顶层 fn、12 const、2 static、1 enum；3 个 cfg(test) mod（tests L3896-4388、review_r2_tiny_classification_tests L4391-4407、review_r5_encoder_thread_accounting_tests L4410-4426），共 527 行、15 个 #[test]、22 个测试 fn（含 helper）。状态 token 原文计数：Mutex 5、Arc< 26、thread:: 6、Atomic 14、mpsc 1、Condvar 1、JoinHandle 3；外部 crate：serde_json、std；文件顶层没有 use crate::，靠 super::StopHandle（L1104）与内联 crate::host::scene（L3813）等路径引用。

职责清单：
- L1-78：模块文档/导入/常量（LATE_CAPTURE、UNKNOWN_GEOMETRY、CAPTURE_FAILED、CAPTURE_TIMEOUT、UNREPRESENTABLE_ROI、CAPTURE_REPLY_GRACE_US、MAX_INTERACTION_RECORDS/TEXT）。
- L82-330：输入/几何/槽位类型：BlockRequest（L82-94）、FrameGeometry（L98-113，impl L115-157）、RecordedInteraction、PreparedBlock（L184-234）、Slot、BlockKey/BucketKey/LiveKey、FeedSnapshot、UnknownEncoding（L322-328）。
- L332-473：编码任务类型：EncodeJob/EncodeResult/EncodeTask、BatchMeta、BatchState、EncodeBatch、impl EncodeBatch。
- L476-699：EncodePool（L476-489 字段；impl L507-699）、ENCODE_THREADS_STARTED/JOINED 静态 AtomicUsize（L494-495）、encode_threads_started/joined、线程创建与回收；L711-981：编码键/几何与批量合并：ENCODER_VERSION、key_of_parts、ready_geometry、expected_ready_geometry、key_of（L774-797，pub）、ready_block、FormatOutcome、run_format、merge_outcomes（L921-981）。
- L990-1027：READINESS 预算、TINY_ENCODE_UNITS、encode_work_is_tiny、due_reply_dependency/keys。
- L1030-1134：PreRoll 结构体（40+ 字段，见下）。
- L1136-1144：impl Default for PreRoll；L1146-3600：impl PreRoll：new/clear/gc/plan/plan_live_feed/poll/submit_settled_blocks/collect_finished/ensure_pool/prewarm_pool_for_pending_block/current_frames/submit/finish/note_live_region/store_watcher_frame/ingest/capture_failed/unknown_label/publish_latest*/take/deliver_live/invalidate/record_device_event/record_voice_activity/remember/normalize_voice_spans/interaction_fingerprint/interactions_for/next_wake_us/dropped/recorded_interactions 等。
- L3602-3893：自由辅助：block_of、clean_interaction_text、bucket_of、host_reason、step_us、live_step、feed_geometry（pub(crate) L3677）、adapter_scale、media_feed（pub L3692）、snapshot_of（L3753）、capture_region（L3782）、matches_requested（L3805）、expected_of（L3812）、expected_of_rect（L3817）、round_half_up、to_i32、to_u32、snapped、is_reserved、origin_of、rect_of、physical。
- L3895-4426：测试（3 个 mod）。

公开/私有类型：pub BlockRequest、FrameGeometry、PreparedBlock、UnknownEncoding、EncodePool、PreRoll、REPLY_READINESS_WALL_BUDGET、key_of、media_feed、encode_threads_started、encode_threads_joined；pub(crate) feed_geometry；私有 Slot/BlockKey/BucketKey/LiveKey/EncodeJob/EncodeResult/EncodeTask/BatchMeta/BatchState/EncodeBatch/EncodeResult/RecordedInteraction/ReadyStore 等。FrameGeometry 被 host/change_watch.rs L18、L83 使用（经 host::preroll::{self, FrameGeometry}）。

状态与共享可变状态：
- PreRoll（L1030-1134）：config、Arc<FrameStore>、timeline、slots/submitted/inflight/tiny_inflight/reply_inflight/readiness_abandoned/skipped 集合、prepared、Option<EncodePool>、pools_created、prewarmed_unused、pool_joined Arc<AtomicUsize>、next_frame/invalidated_through、shared HashMap<u64, Arc<StoredFrame>>、latest Option<Arc<StoredFrame>>、published、generation、dropped VecDeque、specs/unusable/reported/unknown/buckets、bucket_seq、wake Option<StopHandle>、ready ReadyStore、ready_readers、live_due/live_region/view_seen、interactions、last_pointer、last_ingest_us。除 EncodePool 的线程/通道外，全部由 Host 单线程独占。
- EncodePool（L476-489）：jobs/tiny_jobs Sender、results Receiver、results_tx Sender、wake Option<Arc<dyn Fn()+Send+Sync>>、threads Vec<JoinHandle>、tiny_thread Option<JoinHandle>、joined Arc<AtomicUsize>；把 tiny（reply 驱动）与 general 分两条 lane（L478-480），线程池首次提交才启动（线程计数静态 L494-495）。
- EncodeBatch（L441-446）：state Mutex<BatchState>、remaining AtomicUsize、results Sender<EncodeResult>。
- 测试会验证线程数/合并顺序（review_r5_encoder_thread_accounting_tests、each_pool_has_general_workers_and_a_separate_tiny_lane）。

依赖：外部 serde_json/std；crate 根 adapter、contract、host、media、prompt；super::StopHandle（L1104）、crate::host::scene::css_rect_of（L3813）、生产 crate::host::config::HostConfig（L1139 `Default`/L1148 `PreRoll::new`，非 cfg(test)）与测试用 `Viewport`（测试 mod L3904）。逆向依赖（16 个文件、448 处命中：src 6、tests 9、examples 1）：tests/host_preroll.rs 157、tests/verify_video.rs 130、src/host/mod.rs 88、tests/verify_resident.rs 13、src/host/testing.rs 12、tests/w4_high_fps.rs 12、tests/verify_stream.rs 10、src/host/change_watch.rs 7、tests/media_sampling.rs 4、examples/w45_wall_clock.rs 4、tests/encoder_thread_counts.rs 3、src/host/config.rs 2、src/host/program.rs 2。
- 环：host/mod.rs ↔ preroll（Host.preroll L1005、Host 调 preroll 方法；preroll 用 super::StopHandle；host::change_watch 用 FrameGeometry）；preroll 与 testing/perf 的 12 处命中主要是 preroll_feed/PreRoll 等测试脚手架类型名（同名不同物，非依赖环）。
- 测试：3 个 mod 覆盖 merge_outcomes（merge_outcomes_keeps_config_order_and_stops_at_first_fatal_format）、encode pool 双 lane、geometry/expected region（the_expected_region_follows_the_css_rectangle_the_host_sends）、snapshot 未知编码（a_feed_that_names_an_unknown_encoding_is_not_snapshotted，L3983）、交互指纹/语音 span 归一化/tiny 分类/encode 线程计数；tests/host_preroll.rs 直接导入 preroll::{BlockRequest, PreparedBlock, media_feed}（L20），说明这些 pub 名称必须保留。

### 3.6 kernel/src/host/assembly.rs（3,625 行，172,459 字节；占用 #457）

事实：107 个 fn；41 个带可见性的 fn；16 struct、6 enum、12 impl、55 顶层 fn、3 const、1 mod；1 个 cfg(test) mod（tests L3083-3625，543 行，14 个 #[test]，15 个测试 fn），另在 PreparedInputs 内有一个 cfg(test) pub(crate) fn evidence_keys_for_test（L163-166）。状态 token 原文计数：Mutex 2、Arc< 22、Weak< 4、Barrier 1（Barrier 为 wait 工具名，不是同步原语）；外部 crate：std、serde_json。占用 #457 同时改 prompt.rs，标题为移除过期 dead-code allow 与 test-only wrapper；它是否直接改 evidence_keys_for_test 需以 PR diff 复核（本轮未 checkout 开放 PR）。

职责清单：
- L42-233：准备输入模型：PreparedImage/PreparedSample/PreparedBlock/PreparedEntry/PreparedInputs/RoundInputs（L42-233）；staged_capture_valid（L240-264）。
- L270-389：feed 身份/信号/年龄：config_feed_id、capture_feed_key、capture_source_id、refers_to_capture、capture_rejects_unsupported、recipe_feed_is_video、block_feed_key、is_signal_feed、block_frame_max_age_us、block_positional_max_age_us。
- L393-643：Degradation（L393-427）、AssemblyError（L432-480）、Assembled（L484-509）、CommitSuffix/CommitEntry/CommitSuffix impl（L520-643）。
- L650-855：缓存：BudgetEstimateCache（inner: Mutex<BudgetCacheState>，条目用 Weak<CachePoint> 验证身份，L650-769）；CommitSuffixCache（entries、Weak<Value>、Weak<PreparedBlock>，L779-855）。
- L859-1336：工具目录/菜单：DEFINE_LEGACY_EXAMPLE、DEFINE_RICH_EXAMPLE、core_tools（L868-1077）、BASE_CORE_TOOLS、core_tool_names_for、allowed_core_names、trigger_has_usable_macro、core_tool_names、core_tools_for_names/for、with_track_algorithms、with_action_targets、tool、install_action_tools、protocol_of/prefix/prefix_for_host/prefix_for_names、model_limits、host_model_defaults。
- L1340-2082：装配入口 assemble/assemble_dispatch（pub(super)）/assemble_with（核心逻辑，L1352-2082）。
- L2088-2303：evidence_bounds、history_frame_max_age_us、frame_evidence_max_age_us。
- L2305-2392：effort_name、protocol_name、feed_modality、expected_image_load。
- L2396-2977：SuffixPart/AudioTime/ImageOrigin、feed_image_part、image_shape、require_media、suffix_parts、shadow_suffix_blocks、suffix_item、annotation_text、history_shape、item_of、cache_point_chain、estimate_cached、estimate（allow(dead_code) L2834-2849）、apply_image_budget、trim_images、degrade_suffix。
- L2979-3080：text_block、is_model；L3083-3625：测试。

公开/私有类型：pub PreparedImage/Sample/Block/Inputs/RoundInputs、Degradation、AssemblyError、Assembled、CommitSuffix、DEFINE_LEGACY_EXAMPLE、DEFINE_RICH_EXAMPLE、BASE_CORE_TOOLS；pub(crate) PreparedEntry、BudgetEstimateCache、CommitSuffixCache、with_action_targets、host_model_defaults、staged_capture_valid、assemble_dispatch 等；私有 BudgetCacheState、CachedSegmentEntry、CachedToolCatalog、CommittedAudio、CachedSuffix、MatchedEntry、SuffixPart、AudioTime、ImageOrigin 及大量 helper。PreparedEntry 的 evidence_keys_for_test 仅 cfg(test) pub(crate)。

状态与共享可变状态：BudgetEstimateCache.inner: Mutex<BudgetCacheState>（L651）；缓存项通过 Weak 避免延长 CachePoint/Value/PreparedBlock 生命周期（L663、L789、L822）；其余由 Host 单线程调用，PreparedInputs 内含 blocks/entries/Arc 等，未见线程/通道/原子。Arc< 22 与 Weak 4 主要来自缓存键和提交后缀共享数据。

依赖：外部 std、serde_json；crate 根 Handle、Kernel、Rights、Ring、Turn、budget、contract、entries、harness、inference、macros、media、prompt、request_cache、sql_source、transport；super::{Host, ImageEvidenceKey, UsedImageEvidence, image_evidence_key, round::RoundState}（L19）、super::config::ModelConfig（L1322）、super::assembly_cache、super::notices。逆向依赖（28 个文件、177 处命中：src 11、tests 14、examples 3）：host/mod.rs 51、tests/request_cache.rs 37、tests/w5_input.rs 22、src/request_cache.rs 11、tests/host_llm.rs 9、src/host/llm.rs 6、src/host/macro_host.rs 5、tests/w3_stream.rs 5、src/host/round.rs 4、examples/bench_assembly.rs 4、src/prompt.rs 3、src/host/testing.rs 2、tests/active_vision.rs 2、tests/host_parser.rs 2。
- 环：host/mod.rs ↔ assembly（Host 持有 PreparedInputs/CommitSuffixCache/BudgetEstimateCache/staged 并调用 assemble；assembly 依赖 super::Host、ImageEvidenceKey、RoundState、image_evidence_key）；assembly → prompt/request_cache（SuffixBlock/Block/Offer 等）；assembly 使用 harness/budget/inference/macros 类型，反向无直接依赖；request_cache（tests/bench）被 assembly 读取，request_cache 测试引用 assembly（非模块环，仅测试）。
- 测试：1 个 cfg(test) mod 543 行；测试使用 CachePoint::for_test_branch（prompt.rs）与 evidence_keys_for_test；外部 tests/request_cache.rs、w5_input.rs 等固定 PreparedInputs/CommitSuffix 行为。

### 3.7 kernel/src/host/llm.rs（3,013 行，132,970 字节；占用 #482（已合并） #297）

事实（基线 1cdec06；#482 对该文件 +17/-5、净 +12 行并新增 host/model_text.rs）：75 个 fn；20 个带可见性的 fn；9 struct、2 enum、2 impl、44 顶层 fn、5 const、1 type（ParserSetup）；1 个 cfg(all(test, feature = sqlite)) mod errb_handoff_fault_tests（L2838-3013，176 行、2 个 #[test]、14 个测试 fn 含 helper）。状态 token 原文计数：Arc< 8、thread:: 2（均在测试 L2902/L3006）、Atomic 2、Barrier 2（Barrier 类型/字段）；外部 crate：serde_json、std。

职责清单：
- L1-74：模型轮执行器文档与队列/负载预算常量（MAX_OUTPUT_TEXT、NORMAL_MODEL_EVENT_QUEUE_CAPACITY/MAX_EVENT_BYTES/MAX_BYTES、NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES）。
- L77-136：ModelState、CallRecord、Barrier、Sealed、PendingCall、PendingPublication（cfg sqlite）、ModelRound（L139-276）。
- L278-412：impl ModelRound（构造/字段/方法）；L417-480：StreamText。
- L487-624：cfg sqlite 压缩计划 compaction_required/apply_compaction_plan/round_reads_sql 与 not(feature) 分支。
- L628-684：start/round_prefix_authorized；L689-1096：start_at（开启轮次、装配、打开内核流）；L1102-1428：dispatch_during_model_pump、pump/pump_round（流事件解析、意图、失败与结算）；L1439-1504：report_undispatched_rejections、emit_refusals。
- L1509-1715：EventFields/EventOutcome、handle_event、collect_function_results、collect。
- L1721-1812：poll_calls、pair_searches。
- L1815-2171：commit（提交分支）、publish_when_stored（sqlite）、finish_commit。
- L2177-2297：apply_context_edits、edited_context_point、cache_hit_tokens。
- L2300-2362：TimelineAccounting（pub(super)）、timeline_json；L2368-2375：release_normal_payload_budget。
- L2377-2522：abort/end_aborted/drop_intents/reopen_stream；L2525-2634：release_barriers/sync_timeline/profile_of/capture_window/protocol_name。
- L2646-2835：ParserSetup、parser_for、remember_output_item、map_event、tools_error、intent_name。
- L2838-3013：cfg(all(test, sqlite)) 测试。

公开/私有类型：pub ModelState、CallRecord、Barrier、Sealed、PendingCall、PendingPublication（cfg sqlite）、ModelRound、StreamText；pub(super) TimelineAccounting、all_rounds_immediately_ready、release_normal_payload_budget；pub(crate) emit_refusals；私有 EventFields/EventOutcome/ParserSetup 及大多数执行函数。ModelRound 的字段绝大多数 pub（供 intents/macro_host/view/host 读写），它本身是 Host.llm_rounds（host/mod.rs L1060）中的元素。

状态与共享可变状态：ModelRound 内含 closed: Arc<AtomicBool>（L192）、cancel: CancelToken、queue: ChannelSource（传输通道及 backlog）、drain: StreamDrain、barrier: Option<Barrier>、calls/pending_calls、held/deferred/after_deferred 队列、sealed/outcomes BTreeMap、caller_twin: Turn、pending_macros、output/text/symbols、archive_head_version/archive_edit_epoch/archive_wait_since/archive_backpressure/archive_conflict、pending_publication（sqlite）、pending payload 拒绝字段等；都是 Host 单线程独占的轮次状态，闭包/传输通过 Arc/Atomic 标志（closed）与通道交互。文件内无 Mutex/OnceLock/Condvar/线程（除测试 sleep）；Barrier 是轮次同步协议状态，不是线程屏障。
- 依赖：外部 serde_json/std；crate 根 Decision、Handle、Turn、contract::TriggerConfig、inference::Protocol、obs::EventKind、prompt::{Block, Offer, Recipe}、signals::{DeviceFailure, Poll, Reply}、stream_drain::*、timing::{BucketKey, ImageLoad}、tools::{Error, Stream}、transport::{CancelToken, EventSink, TransportEvent}；super::{Host, assembly, intent, notices, intents::{self, Queued}, payload_budget::{...}, parser, round}（L20-29）。另有函数内 crate::{checkpoint::DeviceOutcome, tools::Status}（L1649）与 contract::config::EditOp（L2181）、archive_host（L2226）等仅在 cfg sqlite 分支。
- 逆向依赖（31 个文件、147 处命中：src 6、tests 25）：src/host/intents.rs 48、tests/host_llm.rs 31、src/host/mod.rs 14、src/host/macro_host.rs 8、src/host/payload_budget.rs 4、tests/macro_deps.rs 4、tests/verify_stream.rs 4、src/host/trace.rs 3、src/host/view.rs 3、tests/cancel_effect_terminal.rs 3、tests/notice_tests/handoff.rs 3。
- 环：llm ↔ intents（llm.rs L25 use intents::{self, Queued}，L1284/1316/1334/1387/1773/2458 调 intents::apply_stream/resume_effects/apply_turn/give_back；intents.rs L22 导入 llm::{self, Barrier, CallRecord, ModelRound, PendingCall, Sealed} 并读写 round 状态）；llm ↔ macro_host（macro_host.rs L11 导入 llm::ModelRound，llm.rs L20-29 导入 macro_host 相关）；llm → host/mod.rs ↔ llm（host 持有 ModelRound，llm 修改 Host）；llm → assembly/payload_budget/parser/round。
- 测试：只有 2 个 #[test]（在 errb_handoff_fault_tests，14 fn 含 helper）；依赖 feature = sqlite（默认 features 通过 browser-host 包含 sqlite）。#297 占用标题为 EventBus snapshot clones/单轮 pump 分配/池唤醒优化（同时改 obs/bus.rs、pool.rs），会碰 pump 热路径；#482 已合并并新增 model_text.rs（171 行），把直接派发轮次的模型文本回传 Host，属于从 llm.rs/host/mod.rs 抽出的新边界，值得下一步审计。

### 3.8 kernel/src/host/macro_host.rs（4,016 行，163,357 字节；占用 #196）

事实：77 个 fn；11 个带可见性的 fn；12 struct、5 impl、56 顶层 fn、7 const、1 mod；1 个 cfg(test) mod signal_receipt_tests（L3977-4016，40 行、2 个 #[test]、3 个测试 fn 含 helper）；状态 token 原文计数：Arc< 6、Atomic 7、mpsc 1；外部 crate：serde_json；crate 根 Decision、Ring、State、checkpoint、contract、host、inference、macros、prompt、triggers；super assembly、device_bridge、macro_signal_failure、parser、payload_budget、recovery、round（另 L11-14 super::{Host, intents::Queued, llm::ModelRound, payload_budget::*, device_bridge::*, round::*}）。

职责清单：
- L1-84：文档与预算常量（MODEL_EVENTS_PER_PASS、MODEL_EVENT_MAX_BYTES、MODEL_EVENT_QUEUE_CAPACITY/MAX_EVENT_BYTES/MAX_BYTES、MODEL_CALL_PAYLOAD_MAX_BYTES、MODEL_GLOBAL_PAYLOAD_MAX_BYTES）。
- L88-162：MacroBinding、PendingEffect、PendingCall、PendingModel、ModelLaunch、PendingModelStream。
- L164-207：approval_revoked、next_wake_us。
- L213-263：StepTrace、MacroInvocation。
- L265-294：impl Host（宏相关访问器）。
- L298-393：handle_intent、direct_version/direct_outcome；L400-532：start_direct。
- L535-697：resolve_target、parse_bind、parse_grants、publish_spec、publish_legacy；L706-1068：macro_allowed、finish_publish。
- L1070-1334：required_rights_debug、refresh_symbols、refresh_selector、trigger_has_usable_macro_local、core_allowed_matches、refresh_all、refresh_core_menus。
- L1340-1365：risky_op、effect_resources、capabilities_for；L1368-1547：legacy_def；L1554-1619：legacy_after、adapt_args；L1621-1766：invoke。
- L1771-1837：cancel_round/cancel_all/cancel_ids；L1840-1867：HostAuthority、snapshot_authority；L1872-1951：step_entry_json、emit_progress；L1956-2033：dispose_pending_model、admit_pending_model。
- L2036-2078：PayloadByteCounter、json_payload_bytes、event_payload_bytes；L2087-2358：poll_pending_models；L2363-2376：withdraw_effects、has_pending_effects；L2380-2811：pump。
- L2815-3035：MacroStepHost 定义/impl（spawn_macro_child、runner 回调）；L3038-3116：EffectiveScope/intersect_whitelists/effective_scope/origin_of；L3118-3692：MacroStepHost 第二 impl（step/query/effect 等）；L3694-3963：rights_spec/resolve_query/int_field/text_field/point_of/object_of/button_of/key_code_of/action_of。
- L3969-4016：macro_signal_failure、signal_receipt_tests。

公开/私有类型：pub MacroBinding、MODEL_EVENT_* 常量、MODEL_GLOBAL_PAYLOAD_MAX_BYTES、MacroInvocation；私有 PendingEffect/Call/Model/ModelLaunch/PendingModelStream/StepTrace/HostAuthority/PayloadByteCounter/MacroStepHost/EffectiveScope；pub(super) next_wake_us、has_pending_effects；pub handle_intent/start_direct/pump/cancel_round/cancel_all。MacroInvocation 由 Host.macro_invocations 持有（host/mod.rs L1102）。

状态与共享可变状态：没有模块级 Mutex/OnceLock/thread；PendingModelStream 含 mpsc::Receiver<TransportEvent>、Arc<AtomicUsize> backlog、CancelToken、Arc<AtomicBool> closed、Arc<AtomicU64> queued_bytes、Arc<AtomicBool> overflowed（L153-162）；PendingModel 持 cancel Token、rights、deadline_us、lease、launch、stream、text、payload_bytes/reserved_bytes、usage（L115-143）；其余都是 Host 拥有的集合（macro_invocations、macro_bindings、macro_results、macro_model_requests、payload_budget、caller_scopes）。mpsc 只用于接收传输事件。

依赖：外部 serde_json（另有 std 隐式）；crate 根如上；逆向依赖（7 个文件、29 处命中：src 5、tests 2）：host/mod.rs 18、payload_budget.rs 4、llm.rs 2、recovery.rs 2、intents.rs 1、tests/direct_macro.rs 1、tests/macro_deps.rs 1。调用面很小但都嵌在 Host 主路径中；逆向依赖少不代表可独立（它直接 impl Host 并操作 Host 私有状态/字段，L265-294）。
- 环：macro_host ↔ host/mod.rs（impl Host L265-294；Host 字段/调用）；macro_host ↔ intents（intents.rs L1142 调 macro_host::handle_intent；macro_host.rs L11 导入 intents::Queued）；macro_host ↔ llm（L11 导入 ModelRound；llm 侧导入/调用 macro_host 结算）；macro_host → device_bridge（L13 MacroEffectOrigin/Terminal）、payload_budget、assembly::BASE_CORE_TOOLS/is_model（L1196、L1307）、parser、recovery、round。
- 测试：只有 40 行 cfg(test) 的 signal_receipt_tests（2 个 #[test]）；主要行为靠 tests/direct_macro.rs、tests/macro_deps.rs（少量）与 host_llm 等间接覆盖；#196 仍占用它，且 #196 同时改 host/mod.rs、program/tools，宏相关行为测试应整体回归。

### 3.9 kernel/src/host/intents.rs（1,760 行，69,296 字节；截至 22:30 未占用）

事实：49 个 fn；7 个带可见性的 fn；2 struct、1 mod；1 个 cfg(test) mod tests（L1448-1760，313 行、5 个 #[test]、9 个测试 fn 含 helper）；状态 token：无 Mutex/RwLock/Arc/OnceLock/Atomic/thread（只有测试中 2 处 std::thread::sleep，L1615、L1743）；外部 crate serde_json/std；crate 根 Handle、Kernel、Rights、Turn、archive_host、entries、host、inference、obs、stream_drain、tools、transport、triggers；super device_bridge、intent、macro_host、round；显式 llm 导入 L22。

职责清单：
- L1-30：模块文档（意图→effect/管理/signal/reply；配置快照是硬边界）；imports。
- L34-37：Queued { intent, call_id }（pub）。
- L40-107：apply_stream（先 push 自由文本再 resume）、resume_stream（barrier 时暂存 held）、apply_turn。
- L113-243：archive_edit / archive_sql 的 sqlite 与 not(feature) 分支。
- L245-345：accepts_text、selector_only、dispatch（按 IntentKind 分发到 effect_intent/tool/signal/call/manage 等；L274 用 llm::intent_name；L302 设置 round.barrier）。
- L351-418：with_turn（从 kernel 取/还 turn）、give_back。
- L422-493：creates_self、dependencies_ready、can_resume_effects、resume_effects。
- L496-712：effect_intent（effect 许可、allowed_action、action_wire/compact_text/symbol 写回、effect 入队等）。
- L717-789：tool_effect；L796-865：task_key、selector_of、track_reference、manage。
- L868-1000：signal、signal_failure_message；L1003-1128：call/start_call/run_program；L1131-1143：route_of、macro_intent。
- L1146-1184：lifecycle_verb（“+”、renew/pause/resume/stop/delete/copy/new/fire/sleep 等）、lifecycle_allows、lifecycle_allows_line（依赖 ModelRound.config.output.lifecycle）。
- L1188-1201：allowed_action（allowed output 列表与 Builtin 特殊形式：FillAt/Fill/ScrollAt/Scroll/DblClick/其他 op.name）。
- L1205-1278：action_wire（Effect → Kernel 解析的 JSON 命令：click/click_object/dbl_click/.../virtual_click/speak/display/announce/capture/drag/drag_object；错误文案含 “needs text”“drag needs a source and a destination” 等）。
- L1281-1294：compact_text（C x y; / S text; / 其他报错）；L1297-1305：symbol_code（按 round.symbols 查绑定）；L1307-1317：scroll_of（dx,dy）；L1320-1328：key_code（扫描 device_bridge::key_name 0..=255）；L1330-1338：button_name（Button→left/right/middle/x1/x2）。
- L1341-1446：effect_of_action（Action → Option<Effect>；ButtonUp/DragObject(object<=0) 返回 None；DragObject object>0 才给 DragObject 目标）。
- L1448-1760：cfg(test) tests（Host/ModelRound 级测试：a_turn_the_kernel_refuses_ends_the_round_with_the_reason 等 5 个 #[test]；helper model/host/host_with/round_with_reserved_payload 等）。

公开/私有类型：pub Queued、pub apply_stream/apply_turn/effect_of_action；pub(super) resume_stream/give_back/can_resume_effects/resume_effects；其余私有（CallRequest 私有，dispatch、with_turn、creates_self、dependencies_ready、effect_intent、tool_effect、task_key、selector_of、track_reference、manage、signal、signal_failure_message、call、start_call、run_program、route_of、macro_intent、lifecycle_*、allowed_action、action_wire、compact_text、symbol_code、scroll_of、key_code、button_name）。无自己的持久化状态；函数接收 &mut Host、&mut ModelRound、Turn 等参数，副作用通过 kernel/Host 完成。

状态与共享可变状态：无模块状态，无 Mutex/OnceLock/原子/线程/通道；Queued 只携带 Intent 与 call_id；真正的状态在 Host（见 3.1）与 ModelRound（见 3.7）；测试使用 host::testing::RecordingDevice 与 transport::testing::ScriptedTransport（L1457-1460），不改变生产依赖方向。

依赖：
- 外部：serde_json、std。crate 根：Handle、Kernel、Rights、Turn、archive_host、entries、host、inference、obs、stream_drain、tools、transport、triggers；super device_bridge、intent、macro_host、round；显式 use llm::{self, Barrier, CallRecord, ModelRound, PendingCall, Sealed}（L22）。effect_of_action 生产调用点已确认 3 处：host/config.rs L2278（check_tools 拒绝不可表达 action）、host/llm.rs L2670（remember_output_item 绑定符号/动作）、host/mod.rs L2135（check_symbol_offers 过滤）；因此必须保留 host::intents::effect_of_action 的 pub 路径。
- 纯 helper 调用面（全仓 grep）：action_wire 仅 intents.rs L583/L1205；compact_text 仅 intents.rs L632/L1281；allowed_action 仅 L538/L1188；scroll_of 仅 L1235/1239/1243/L1307；key_code 仅 action_wire 与 effect_of_action（经 device_bridge::key_name）；button_name 仅 effect_of_action；lifecycle_verb 仅 lifecycle_allows_line；effect_of_action 在 3 个生产文件。tests 目录没有直接命中这些私有 helper 名（行为经 Host-level 测试间接覆盖）。
- 逆向依赖（20 个文件、128 处命中：src 12、tests 6、examples 2）：tests/voice_control.rs 32、src/host/llm.rs 23、src/pool.rs 16、src/host/mod.rs 9、src/host/macro_host.rs 8、tests/pool.rs 8、src/adapter/stdio.rs 7、tests/trigger_wiring.rs 4、src/host/trace.rs 3、src/host/view.rs 3、tests/host_program.rs 3、src/host/config.rs 2、src/host/program.rs 2、src/obs/report.rs 2。
- 环：intents ↔ llm（intents.rs L22 imports llm；llm.rs L25 imports intents，L1284/1316/1334/1387/1773/2458 调用 intents 函数）；intents ↔ macro_host（L1142 调 macro_host::handle_intent；macro_host.rs L11 导入 intents::Queued）；intents → device_bridge（key_code 调 key_name L1324）；intents → entries/tools（allowed_action、Action 类型）；intents → host/mod.rs（Host 方法/字段）。
- 测试：5 个 #[test] 都在 Host/ModelRound 级（需要 RecordingDevice/ScriptedTransport、ManualClock 等）；对候选 A 的纯映射没有直接单元测试（这是候选 A 必须补 characterization 测试的原因）。

### 3.10 kernel/src/host/device_bridge.rs（2,583 行，100,444 字节；占用 #276）

事实：93 个 fn；58 个带可见性的 fn；15 struct、6 enum、3 trait、4 impl、13 顶层 fn、2 const；无 cfg(test) mod，无 #[test]（0 行内部测试）；状态 token 原文计数：Arc< 15、Atomic 3（均为函数参数 Option<&AtomicBool>，L885、L1649；未持有 Atomic 字段）；外部 crate：serde_json、std；crate 根 checkpoint、host；super recovery、round。

职责清单：
- L1-42：文档、导入。
- L43-81：OutputSink trait（L43-46，停止/输出回调）、NullOutput（L50-55）、ApprovalHook（L59-66）、HitTestHook（L72-74）、BridgeContext（L77-81）。
- L86-124：BridgeEvent（L86-124）；L128-142：BridgeStats；L145-149：PendingKind；L153：RECEIPT_LIMIT；L155-248：action_id、Pending、MacroEffectOrigin/MacroEffectTerminal/MacroEffectState、add_macro_fields。
- L251-286：Settlement/Refusal/LocalEffect/CandidateConsumer。
- L289-345：DeviceBridge 结构体（30 个字段）。
- L349-405：Held、PendingInput、InputAction、ScenePoint、SCENE_HISTORY、PendingRelease。
- L407-1644：impl DeviceBridge：new/with_approval/with_hit_test、stats、receipts/remember/recover、records/possible_record、pending、pending_releases、macro_effect_parent/pending_rounds/outstanding/is_closed/is_estopped、set_policy/install hooks、request_scene/candidates/candidate_feed、take/forget 请求、request_capture、track_local/track_program_effect/track_effect/track_macro_effect/track_macro_step/register_macro_effect/macro_effect_ledger/note_macro_terminal/forget_macro_effects/macro_effect_origin/terminal/set_macro_terminal、take_local_uncertain/watch_local_uncertain/has_pending_kernel_stream、invalidate/clear/cache/candidates、track_scene、send_tracked_release、dispatch/dispatch_interruptible、poll/poll_messages、cancel_pending*/release_for/ release_scene_holds/release_owned_inputs/defer_release/release_inputs/release_all_for_shutdown/abandon_releases/estop、settle_response/settle_leftovers/abandon_pending/settle_pending_with/settle_input/settle/settle_local、take_settled/take_program_receipts。
- L1648-2060：SubmitState、submit（把 effect 提交到 device、构造 ActRequest、填入 held/pending 等）；L2063-2105：refuse；L2110-2120：ttl_of；L2123-2150：rights_of；L2153-2497：Translated、translate（把 Action/Op 翻成设备 ActRequest 或本地输出动作）；L2500-2526：element_of/element_kind；L2531-2558：key_name；L2560-2583：mouse_button_name/mouse_button/security_button。

公开/私有类型：pub OutputSink、NullOutput、ApprovalHook、HitTestHook、BridgeContext、BridgeEvent、BridgeStats、MacroEffectOrigin、MacroEffectTerminal、DeviceBridge；pub(super) add_macro_fields；pub key_name；私有 PendingKind/action_id/Pending/Settlement/Refusal/LocalEffect/CandidateConsumer/Held/PendingInput/InputAction/ScenePoint/PendingRelease/SubmitState/Translated 等。

状态与共享可变状态：DeviceBridge 的 30 个字段全部是 Host 独占的同步状态（Vec/VecDeque/Option/Arc 依赖/配置/策略），无 Mutex/OnceLock/thread/mpsc；仅 dispatch_interruptible 借用调用者的 AtomicBool 停止标志（L885、L1649），不拥有原子状态；Arc 用于 device/approval/hit_test/output 的共享 trait 对象。

依赖：外部 serde_json/std；crate 根 checkpoint::{DeviceActionId, DeviceOutcome, DeviceRecord}（L151）；super recovery、round（L163、L506、L513、L1524-1525）；逆向依赖（11 个文件、62 处命中：src 7、tests 4）：host/mod.rs 22、tests/host_bridge.rs 15、intents.rs 5、bin/hr-host.rs 4、tests/change_watch.rs 4、macro_host.rs 3、testing.rs 3、tests/host_program.rs 3、audio_request_cli.rs 1、voice_query_cli.rs 1、tests/voice_control.rs 1。
- 环：device_bridge ↔ round/recovery（super::round::RoundState 与 super::recovery::hc）；device_bridge → checkpoint；host/mod.rs 持有并驱动 DeviceBridge；intents/macro_host 通过 key_name 与宏效应类型引用它；#276 会改 key_name（“stack-formatted key_name”），因此 key_code/action_wire 对 key_name 的 golden 测试要等 #276 合并后对齐，但新文件提取本身可独立进行（只读依赖）。
- 测试：无文件内测试；tests/host_bridge.rs 等 4 个集成文件覆盖；#276 同时改 triggers.rs，相关回归要避开/协调。

### 3.11 kernel/src/harness.rs（3,361 行，141,726 字节；占用 #477）

事实：115 个 fn；36 个带可见性的 fn；6 enum、10 struct、7 impl、33 顶层 fn、1 const、2 type；无 cfg(test) mod，无 #[test]（0 行内部测试）；状态 token 原文计数：Mutex 4、Arc< 11（History.archive 的 Option<Mutex<Archive>> L555、L981；与测试钩子等）；外部 crate serde、serde_json、std；crate 根 QueuedConfigEvent、Ring、budget、checkpoint、content_class、contract、history、prompt、triggers。

职责清单：
- L1-40：文档/导入、Error/Result。
- L45-84：HarnessEvent（L45-60）、HarnessFault（L62-84，doc(hidden)，注释说明它留在生产构建是因为集成测试链接普通库，L64-66）、OPS 常量（L88-90）。
- L93-160：schema_op/schema_for/schema/id/write_id/valid/ceiling/split/split_marks。
- L166-275：rights_of、bits_rights、capability_bits、verb_names、map_error、map_replace、map_register、handle_of、ring_of、kernel_ring、effort_of、effort_back。
- L279-340：Bridge：借用 Kernel、Turn、History 与 handle/ring 查询。
- L346-448：AnchorRefusal、AnchorTrim、AnchorEvent、NodeBinding、Lineage、node_id/node_anchor/malformed_node_anchor。
- L452-547：cfg(feature = sqlite) 的 tool_key/Families/protected/cuttable/shape_item（工具物品家族与可切割规则）。
- L553-895：History（L553-559：archive Option<Mutex<crate::history::Archive>>、storage OnceLock<Mutex<...>>、cuts 等）及 impl（archive、archive_mut、reads_chain、secured、allow、withdraw、live_grants、lineage 等）。
- L897-921：Harness 结构体（kernel、pending_slots、perms、configs、states、staged、extra、events、history、anchors、fault、clock、browser_children）。
- L922-3103：impl Harness：new/kernel/kernel_mut/set_registration_pending/archive*/set_clearance/contract_reads/contract_manages_read/set_content_classes/drain_anchor_events/host_prefix/node_outcome/node_access/node_point/node_bound/inherited_lineage/archived_chain/check_inherited/inject_fault（L1178，doc hidden）/drain_events/take_harness_events/archive_read_source/archive_read_live/handle/legacy/present/resolve/has/allow/set_ceiling/withdraw/prune/advance/deadline/ready/ready_skipping/finish/adopt_all/sync_states/exposure/legacy_line/check_scope/legacy_extra/tg_call/over_long/tg/prepare/authorized/inherited_point/check_direction/prefix_for/check_binding/free_id/grant_anchored_prefix_read/execute（L2371-2906）/capabilities/created_rights/check_slot/check_period/apply_legacy/anchor_point/prune_routes。
- L3110-3162：InheritedPolicy、inherited_policy、validate_inherited_policy、apply_inherited_policy。
- L3166-3234：Prepared、Step、LegacyChange、Directory。
- L3237-3298：periodic_source、legacy_blocks；L3301-3361：impl Harness checkpoint_export/checkpoint_permissions/checkpoint_restore。

公开/私有类型：pub Error、HarnessEvent、HarnessFault（doc hidden）、AnchorRefusal、AnchorTrim、AnchorEvent、Harness；私有 Result(type)、Bridge、NodeBinding、Lineage、History、InheritedPolicy、Prepared、Step、LegacyChange、Directory 等；pub(crate) id 等（L117-121）。browser_children 为 pub(crate)。

状态与共享可变状态：Harness 为单线程同步状态（无内部 Mutex/thread/通道），但 History.archive 为 Option<Mutex<crate::history::Archive>>（L555；L959-988 以锁访问 archive，L981 替换历史 archive 并写回），这是它与 history 模块共享的锁边界；Arc< 11 主要为 History 的存储/锁、Lineage/授权记录等。fault 字段为测试钩子；browser_children pub(crate) 后续被调用。
- 测试钩子：HarnessFault（L68-84）与 Harness::inject_fault（L1177-1181）是 #[doc(hidden)] 生产 API，仅集成测试通过普通库设置（L62-67 注释）；无 #[cfg(test)] 可用，因为集成测试看不到 #[cfg(test)] 项。
- 依赖/逆向：外部 serde/serde_json/std；crate 根如上。逆向依赖（38 个文件、206 处命中：src 12、tests 24、examples 2）：tests/harness_contract.rs 44、host/mod.rs 22、tests/correction_w2.rs 21、tests/adapter.rs 18、src/resident.rs 10、src/archive_host.rs 7、tests/anchor_nodes.rs 6、tests/capability_revoke.rs 6、tests/stream_turn.rs 6、src/browser.rs 5、tests/archive_host.rs 5。
- 环：harness ↔ history（L555/L959-988 持 Archive Mutex；history 调 harness::id）；harness → triggers（L25 triggers::{Event, Source}、L218-232 映射 Register/ReplaceError）；harness → checkpoint/budget/contract/prompt；triggers → harness（L1405 crate::harness::id）、history → triggers（Target 匹配）；host/mod.rs 持有 Harness（L936）并调用 harness_mut。因此 harness 位于 host/history/triggers 的强连通分量中，不能先独立成 crate；但其内部的纯函数（map_*、bits_rights、schema_*、check_*、Step 状态机）可在后续按题目/协议边界提取。

### 3.12 kernel/src/triggers.rs（3,857 行，153,577 字节；占用 #276）

事实：128 个 fn；91 个带可见性的 fn；9 enum、10 struct、14 impl、27 顶层 fn、1 const；无 cfg(test) mod，无 #[test]；状态 token 原文计数：Arc< 15（类型签名/共享配置），无 Mutex/RwLock/OnceLock/Atomic/thread/mpsc/channel 命中；外部 crate serde_json/std；crate 根 Carried、Decision、Outcome、QueuedConfigEvent、Ring、change、contract、entries、harness、programs、prompt、roi、signals、tools。

职责清单：
- L1-27：文档/导入；L28-70：Target、Source、Trigger、ScheduleState。
- L80-183：Event/EventRef（to_json/from 等）。
- L185-222：ConfigRuntime（调度器私有状态，见下）。
- L228-261：TickLedger/TickEvent。
- L267-284：EVENT_PENDING_MAX_US、PendingOffer；L289-332：EventLedger/EventNotice；L339-393：SignalAttempt/SignalReport。
- L396-528：event_identity/event_notice/drop_pending_slot/merge_pending_slot/drop_fresh_event_slot/record_dropped_offer/Plan/carries_parked_prefix。
- L532-693：TargetError/RegisterError/ReplaceError 及 Display/Error impl。
- L695-836：ms、matches_name/matches_unnamed、subscription_name、Slot（宏/定时/外部源槽位字段与 impl）、Delivery、checked_payload、jitter_us、first_slot、arm、due_of、tick_due、due_after。
- L843-1072：advance_periodic_after_fire、advance_periodic_blocked、halted/exhausted/single_round/grace_schedulable。
- L1084-1133：scheduling_leaf、diff、normalized。
- L1138-1199：register_roi_trigger/register_roi_in_ring/roi_plan/target/register_trigger。
- L1202-1243：register_in_ring；L1250-1326：config_of、register_config/register_config_with。
- L1332-1471：can_adopt、install_instance、can_reincarnate、commit_reincarnate。
- L1474-1619：config、has_named_subscription、state、stop_firing、can_stop_firing、is_stopped、live_instances、latest_version。
- L1636-1804：replace_config、check_replacement、commit_replacement、suppress_terminal。
- L1808-1827：record_config_event、drain_events、drain_config_queue。
- L1832-1863：settle；L1868-1944：ready/ready_skipping。
- L1949-2154：deliver/deliver_with/deliver_external_to/program_signal/signal_named/signal_named_with/signal_named_with_report。
- L2157-2233：next_due_us、tick_ledger、take_tick_events、next_pre_roll_us、expire。
- L2258-2454：trigger/trigger_retaining/deliver_frame_change_to/signal/signal_with/signal_with_report/signal_via_host/directed_report/deliver_signal*。
- L2478-2675：deliver_checked_traced/delivery_failure_reason/deliver_checked/record_sender。
- L2689-2804：fire、target_of；L2808-2944：expired_at、instance_rights、can_admit、check_target。
- L2948-3019：subscribers、signal_subscribers、end、activate_pending。
- L3024-3188：install_config、settle_fire_limit、complete_config；L3191-3623：fire_config（事件/定时/外部/条件源的主要解释器，约 433 行）。
- L3629-3856：retry_pending_event、settle_pending_events、discard_pending_offer/discard_all_pending_events、has_pending_event、pending_event_*、next_pending_event_deadline_us、event_ledger、take_event_notices。

公开/私有类型：pub Target、Source、Trigger、Event、EventRef、TickLedger、TickEvent、EVENT_PENDING_MAX_US、EventLedger、EventNotice、SignalAttempt、SignalReport、RegisterError、ReplaceError；pub(crate) ScheduleState、ConfigRuntime、PendingOffer、Plan、Delivery；私有 Slot、TargetError 等。

状态与共享可变状态：全部为纯同步值/集合，由 Kernel 拥有。ConfigRuntime（L187-222）字段：base、tick、matched: Option<bool>、cooldown_until、last、owed: u32、owed_due: VecDeque<u64>、spent、opportunities、ticks_skipped、ticks_coalesced、ticks_admission_refused、pending_due、trailing_due、pending_offer、event_offered/admitted/merged/dropped；无 Mutex/OnceLock/Atomic/thread/通道，Arc< 15 仅签名/共享类型；无 OnceLock。Slot 等包含调度用的状态；事件/定时触发逻辑是纯状态机 + 明确时间注入（now 参数）。

依赖/逆向：外部 serde_json/std；crate 根见上；逆向依赖（187 个文件、720 处命中：src 37、tests 135、examples 15）——所有目标文件中调用面最大：tests/macros.rs 52、tests/w5_input.rs 34、host/mod.rs 26、harness.rs 24、tests/kernel_contract.rs 23、tests/w3_stream.rs 21、tests/sql_program.rs 19、src/tools.rs 15、tests/direct_macro.rs 15、src/checkpoint.rs 14、src/host/macro_host.rs 14、tests/host_program.rs 12、tests/managed_lifecycle.rs 12。tests 目录有 135 个文件引用 triggers，说明其公开 API 是主要契约面，任何签名变化代价极高。
- 环：triggers ↔ harness（triggers.rs L1405 调 crate::harness::id；harness.rs L25 导入 triggers::{Event, Source}，L218-232 映射错误）；history → triggers（history.rs L3665/L4673 匹配 triggers::Target；triggers.rs 不引用 history，RegisterError::Archive(String) L606 的载荷是 String，不存在 triggers→history 直接依赖）；triggers → change/signals/tools/entries/programs/roi/prompt/contract；host/mod.rs 与 llm/intents/macro_host 广泛使用 triggers；无文件内测试，全部靠外部集成测试。
- 候选评估：triggers 的纯调度 helper（diff、normalized、advance_periodic_*、due_of、jitter_us、scheduling_leaf、Slot 到期计算）是潜在纯计算边界，但该文件被 #276 占用，且公开 API 被 187 个文件牵引；不建议作为第 1 步。

## 4. 生产代码 vs 测试代码

### 4.1 逐文件测试统计（1cdec06 基线）

| 文件 | 总行 | cfg(test) 相关门控 | cfg(test) mod 行数（占比） | #[test] 数 | 测试 fn 数（含 helper） | 带可见性 fn 总数 | 生产构建包含？ |
|---|---|---|---|---|---|---|---|
| host/mod.rs | 8,663 | 3 个 cfg(test) mod + cfg(test) fn/use | 279（3.2%） | 6 | 13 | 154 | 全部（测试 mod 仅测试构建） |
| host/testing.rs | 5,457 | 无 cfg(test)，仅 perf 内 feature/windows 分支 | 0（但 4,707 行 perf=86.3% 是测试/测量脚手架） | 1 | 0（按 cfg test mod 统计；perf 内含 1 test） | 110 | 全部，含 perf、RecordingDevice；默认库与生产 CLI 依赖 |
| history.rs | 4,970 | 2 个 cfg(test) mod；模块在 lib.rs 受 cfg(feature=sqlite) 门控 | 221（4.4%） | 6 | 11 | 113 | 默认 features 含 sqlite，因此包含 |
| host/config.rs | 4,447 | 1 个 cfg(test) mod | 945（21.2%） | 40 | 42 | 21（另有 45 struct/12 enum 等主要 pub 类型） | 全部（非测试部分） |
| host/preroll.rs | 4,426 | 3 个 cfg(test) mod | 527（11.9%） | 15 | 22 | 47 | 全部（非测试部分） |
| host/assembly.rs | 3,625 | 1 个 cfg(test) mod + cfg(test) pub(crate) helper | 543（15.0%） | 14 | 15 | 41 | 全部（非测试部分） |
| host/llm.rs | 3,013 | cfg(all(test, feature=sqlite)) 1 mod；PendingPublication cfg sqlite | 176（5.8%） | 2 | 14 | 20 | 全部（测试 mod 仅在 sqlite 测试构建） |
| host/macro_host.rs | 4,016 | 1 个 cfg(test) mod | 40（1.0%） | 2 | 3 | 11 | 全部（非测试部分） |
| host/intents.rs | 1,760 | 1 个 cfg(test) mod | 313（17.8%） | 5 | 9 | 7 | 全部（非测试部分） |
| host/device_bridge.rs | 2,583 | 无 | 0 | 0 | 0 | 58 | 全部 |
| harness.rs | 3,361 | 无 | 0 | 0 | 0 | 36 | 全部（含 doc(hidden) 测试钩子） |
| triggers.rs | 3,857 | 无 | 0 | 0 | 0 | 91 | 全部 |

说明：带可见性 fn 数包含 pub、pub(crate)、pub(super)、pub(in ...)；测试 fn 数是 cfg(test) mod 内所有 fn（含 helper）；#[test] 数按源码中 #[test] 标记统计。项目级：kernel/src 有 159 个 .rs，kernel/tests 有 262 个 .rs 共 224,555 行（含空行；非空行 214,053），kernel/examples 有 42 个 .rs；kernel/Cargo.toml 没有 [dev-dependencies]、[[test]]、[[bench]] 声明；默认 features = browser-host + ureq，browser-host = sqlite + 图像依赖，因此默认构建和默认测试包含 sqlite 分支。docs/TESTING.md 的推荐命令使用 --all-features（L8 cargo check --locked --manifest-path kernel/Cargo.toml --all-targets --all-features，以及逐条 --test 命令）。

### 4.2 生产构建中的测试辅助 API / 测试钩子清单

- host/mod.rs L1899-1906：#[doc(hidden)] pub fn Host::set_accepted_payload_budget_for_test；L64-65、L115、L8376、L8474、L8614 为 cfg(test) 项。
- host/testing.rs：整个 pub mod testing 与 pub mod perf 未受 cfg(test) 门控；L5128 的 #[test] 在普通库源码中；RecordingDevice 被生产 CLI 使用（audio_request_cli.rs L20/L356；voice_query_cli.rs L20/L471；bin/hr-host.rs L35-38/L3782/L3785）。
- host/assembly.rs L163-166：#[cfg(test)] pub(crate) fn PreparedInputs::evidence_keys_for_test（#457 正在处理同类 死代码 allow/test-only wrapper）。
- harness.rs L62-84 HarnessFault（#[doc(hidden)] pub enum）与 L1177-1181 Harness::inject_fault（#[doc(hidden)] pub fn）；注释明确说明 “It stays in the production build because the tests that need it are integration tests: they link against the ordinary library, where #[cfg(test)] items do not exist.”（L64-66）。
- history.rs L865-869：#[doc(hidden)] pub fn Archive::limit_pages（测试强制 SQLITE_FULL）。
- host/llm.rs L133-136 PendingPublication（cfg sqlite）；L2838 cfg(all(test, sqlite)) 测试 mod。
- kernel/src/lib.rs L37 pub mod testing（根测试模块，含 MockClock/QueueSource 等，由 kernel/tests/* 与 examples/bench_drain 使用）；与本任务中的 host::testing 是不同模块，但同样说明测试设施位于普通库中。
- 外部测试目录 kernel/tests/ 有 262 个文件、224,555 行（含空行；非空行 214,053）；大量测试 helper/fixture 直接使用 lib 的 pub API（例如测试驱动 HostDeps::new(Arc::new(RecordingDevice::default()))、ScriptedTransport、perf::*、Harness::inject_fault、Archive::limit_pages）。

### 4.3 测试夹具与生产类型混合的最高影响点（按影响排序）

1. host/testing.rs 的 pub mod perf（L751-5457，4,707 行）与 RecordingDevice（L115-584）：未门控进入默认库；perf 顶部直接 use Host、HostDeps、HostConfig、assembly、obs、transport、security 等生产类型；perf 自带线程/进程（Saturator、cross_process 启动浏览器适配器）和 #[test]（L5128）。影响：库构建时间/二进制体积、adapter 协议变动同时触碰 perf、测试脚手架被外部使用者当作稳定 API（tests/perf_host.rs、examples/bench_host.rs、examples/scoped_desktop.rs、bin/hr-host.rs 测试 L2866）。与此同时 RecordingDevice 被生产 operator CLI 使用，不能整体 cfg(test)。
2. host/mod.rs 的 Host 状态/方法与其内部 279 行测试：Host 88 字段 + 104 pub 方法 + 104 处 cfg(sqlite) 与语音/设备泵/归档/模型/宏/候选源全部内联；其测试使用 host::testing 与 transport::testing，生产与测试依赖都压在 Host 公开 API 上。最佳拆分顺序应先外移已闭合的类型/线程（DevicePump、Voice 类型），而不是一次拆 Host。
3. host/config.rs 的 945 行测试（21.2%）与生产 static FIELDS 文档表：config 同时定义 45 struct/12 enum 的 serde 形状、默认值、校验、计划解析和文档表；40 个 #[test] 在文件内，而 71 个外部测试文件依赖其字段。它适合“schema 类型/纯校验”后续分文件，但 serde 路径/别名/默认值/字段可见性风险高，且 #417/#267 占用。
4. harness.rs 的 HarnessFault/inject_fault doc(hidden) 生产测试钩子：为集成测试保留在普通库，但也是公开 API（#[doc(hidden)] 仍可被外部使用）；任何 crate 拆分/可见性收缩都会破坏 38 个逆向依赖文件中的测试。
5. history.rs 的 Archive::limit_pages 与 Writer/Archive 测试：2 个测试 mod 仅 4.4%，但其 69 个外部测试文件覆盖 ACL/内容标签/回放；limit_pages 是生产可见测试钩子。history 是 feature=sqlite 依赖的核心存储，需要保持 on-disk schema/迁移/撤销 sidecar 格式不变。
6. triggers.rs / device_bridge.rs 的零内部测试：两者完全依赖外部集成测试（187 个文件与 11 个文件引用）；不是混合，而是“生产类型无内部测试、外部测试直接钉死公开 API”，提取时回归成本高。

## 5. 模块耦合与环

### 5.1 关键依赖边（均含源码证据）

| 方向 | 证据 |
|---|---|
| host/mod.rs → config | host/mod.rs L18 mod config、L56 use config::HostConfig；config.rs L2278 super::intents::effect_of_action、L2623 crate::host::tracking、L3492 测试 use Host |
| config → host / intents | config.rs L2278 super::intents::effect_of_action、L2623 crate::host::tracking、L20 super::notices::NoticeConfig |
| host/mod.rs → llm | host/mod.rs L58 use llm::ModelRound、L1060 llm_rounds: Vec<ModelRound>；llm.rs L20-29 use Host/assembly/intents |
| llm ↔ intents | llm.rs L25 intents::{self, Queued}、L1284 apply_stream、L1334 resume_effects、L1387/2458 apply_turn、L1773 give_back；intents.rs L22 llm::{self, Barrier, CallRecord, ModelRound, PendingCall, Sealed} |
| llm ↔ macro_host | macro_host.rs L11 use super::llm::ModelRound；llm.rs L1103 `super::macro_host::has_pending_effects`、L2389 `super::macro_host::cancel_round`（L20-29 的 use 列表不含 macro_host） |
| intents ↔ macro_host | intents.rs L1141-1143 macro_intent → super::macro_host::handle_intent；macro_host.rs L11 intents::Queued |
| intents → device_bridge | intents.rs L1324 super::device_bridge::key_name |
| macro_host → device_bridge | macro_host.rs L13 super::device_bridge::{MacroEffectOrigin, MacroEffectTerminal} |
| host/mod.rs ↔ assembly | host/mod.rs L60、L1068 prepared、L1071 suffix_cache、L1077 budget_cache；assembly.rs L19 use super::{Host, ImageEvidenceKey, UsedImageEvidence, image_evidence_key, round::RoundState} |
| host/mod.rs ↔ preroll | host/mod.rs L59 use preroll::PreRoll、L1005 preroll: PreRoll；preroll.rs L1104 wake: Option<super::StopHandle>、L1139/1148 HostConfig（生产 Default/new） |
| host/mod.rs ↔ device_bridge | host/mod.rs L57、L1004 bridge: DeviceBridge；device_bridge.rs L151 checkpoint、L163 super::recovery::hc、L506/513 super::round::RoundState、L1524 crate::host::round::Phase |
| host/mod.rs ↔ harness | host/mod.rs L48 use harness::Harness、L936 harness: Harness、L1794/1798 harness()/harness_mut() |
| history ↔ harness | harness.rs L555 archive: Option<Mutex<crate::history::Archive>>、L959-988 archive/archive_mut/set_archive；history.rs L1474、L3618、L4145 crate::harness::id |
| history → triggers（单向，非环） | history.rs L3665、L4673 匹配 crate::triggers::Target::Program/Function；triggers.rs 不引用 history（L606 RegisterError::Archive(String) 为 String 载荷） |
| triggers ↔ harness | triggers.rs L1405 crate::harness::id；harness.rs L25 triggers::{Event, Source}、L218-232 map_replace/map_register |
| assembly → host/mod.rs / request_cache / prompt | assembly.rs L19 super::{Host, ...}、L2639 crate::request_cache::SuffixBlock、L35 crate::media::frame::Annotation；request_cache 测试反向引用 assembly |
| llm → host/mod.rs / assembly / payload_budget | llm.rs L20-29、L1649、L2181、L2226；assembly::CommitSuffix 字段 L199；payload_budget 导入 L26 |
| triggers → change/signals/tools/entries/programs/roi/prompt | triggers.rs 导入列表 L1-27；L40-53 Source、L80-104 Event；工具/信号/程序事件类型 |
| harness → checkpoint/budget/contract/prompt | harness.rs 导入 L1-40；L62-84 HarnessFault；L2371-2906 execute |

### 5.2 强连通分量（模块级环）

- C1 = {host/mod.rs, host/config.rs, host/llm.rs, host/intents.rs, host/macro_host.rs, host/assembly.rs, host/preroll.rs, host/device_bridge.rs, host/harness.rs, host/program.rs, host/round.rs, host/view.rs, host/...}：Host 持有几乎所有子模块状态，子模块又通过 super::Host 读写 Host；Rust 同 crate 内允许这种环，但把它切 crate 会立即撞到双向依赖。
- C2 = {harness, history, triggers}：Harness 持 History/Archive 锁；history 调 harness::id 并匹配 triggers::Target；triggers 调 harness::id；不存在 triggers→history 直接边（history→triggers 为单向）。
- 另：config ↔ host（见上）；harness ↔ kernel（Kernel 字段/方法）与 checkpoint/budget 的类型层环。
- 结论：可独立提取的边界必须先把闭包限制在“纯类型/纯函数/独立线程状态”内，不经过 Host、ModelRound、Kernel、Archive 的实例方法。候选 A、B、C 的 DevicePump 都满足或基本满足该条件（B 的 capture_region 只读 SceneState 纯值）。

## 6. 模块边界候选

### 6.1 候选 A（已由 PR #486 实施，原首选；勿重复开 PR）：intents 的 action-wire 纯映射

- **当前状态（复核时）**：PR #486（`refactor/intents-action-wire`）已于 22:31:22 开放并占用 `kernel/src/host/intents.rs`，新增 `kernel/src/host/intents/action_wire.rs`，保持 `host::intents::effect_of_action` 导出；本候选已实施，等待复核/合入。复核 #486（head dd62d4f）：2 文件 +318/-308；`intents.rs` +5/-308，新文件 `intents/action_wire.rs` +313；实际迁入 **11 个函数**（原候选 8 个 + `lifecycle_allows`、`lifecycle_allows_line`、`symbol_code`，新增 `use super::super::llm::ModelRound`），未新增任何 `#[test]`/`#[cfg(test)]`。以下保留原设计边界与验收记录，并标明实际实施差异，供后续增量补纯函数表/错误文案 golden 测试使用。

- 已实施形态（#486）：在 kernel/src/host/intents.rs 内声明 mod action_wire;，新增 kernel/src/host/intents/action_wire.rs（host/intents.rs 是文件模块，Rust 2018 允许子模块位于 host/intents/ 目录；不需要改 host/mod.rs，从而避开 #397/#201/#196）。intents.rs 实际声明 `mod action_wire; use action_wire::*; pub use action_wire::effect_of_action;`，保持 host::intents::effect_of_action 路径不变。
- 原设计候选（8 个函数，254 行，按基线行号）；#486 实际迁入 11 个函数/302 行（额外包含 lifecycle_allows/lifecycle_allows_line/symbol_code）：
  - allowed_action L1188-1201（14 行；依赖 entries::Builtin::allowed_output）
  - action_wire L1205-1278（74 行；serde_json::json!；错误文案）
  - compact_text L1281-1294（14 行；Compact 协议 C/S 文本）
  - scroll_of L1307-1317（11 行；“dx,dy” 解析）
  - key_code L1320-1328（9 行；扫描 device_bridge::key_name 0..=255）
  - button_name L1330-1338（9 行；Button 名称）
  - effect_of_action L1341-1446（106 行；Action → Option<Effect>，保留 pub）
  - lifecycle_verb L1146-1162（17 行；静态生命周期动词解析，纯函数）
- 实际迁移差异：#486 把 lifecycle_allows/lifecycle_allows_line（L1164-1184，读 round.config.output.lifecycle）与 symbol_code（L1297-1305，读 round.symbols）也迁入 `action_wire.rs`（顶层引入 `use super::super::llm::ModelRound`）；仍留在 intents.rs 的是 action_wire 的调用上下文 effect_intent（L496-712）与所有 Host &mut 函数。
- 依赖方向（单向无环）：原 8 函数闭包仅依赖 crate::entries::Builtin、crate::host::intent::{Effect, IntentTarget, Op}、crate::input::Button、crate::tools::Action、crate::host::device_bridge::key_name、serde_json，不依赖 Host、ModelRound、Kernel、Archive、时间、锁/线程；#486 实际多迁入的 3 个函数只读 `llm::ModelRound`（`action_wire.rs` 顶层 `use super::super::llm::ModelRound;`），整体仍不依赖 Host/Kernel/Archive/锁/线程。intents.rs → action_wire（仅此一个方向）；host/config.rs:2278、host/llm.rs:2670、host/mod.rs:2135 对 effect_of_action 的路径不变。
- 影响面（#486 实际）：2 文件 +318/-308 行（`intents.rs` +5/-308，新增 `intents/action_wire.rs` +313），保持公开路径、序列化格式、事件与时钟不变；不改 host/mod.rs、Cargo.toml、无持久化/迁移影响。
- 公共 API/行为/序列化/计时风险：
  - action_wire 产出的 JSON 字段名/形状/数值（例如 {"click":{"x":..,"y":..}}）、错误字符串（“{} needs text”、“drag needs a source and a destination; this command carries one”、“{} cannot act on {:?}”、“scroll text is \"dx,dy\"”、“unknown key name {}”）会被 kernel 解析或经 llm::tools_error 回给模型，必须逐字保持不变（error string 也是协议可观察面）。
  - key_code 依赖 device_bridge::key_name 的当前输出格式；#276 标题含 stack-formatted key_name 且占用 device_bridge.rs/triggers.rs，合并后需复跑 action_wire 的 key 映射测试（新文件本身与 #276 无文本冲突）。
  - allowed_action 对 FillAt/Fill/ScrollAt/Scroll/DblClick 的特殊分支依赖 Builtin::allowed_output；保持分支顺序与空列表直接 true 的语义。
  - 无持久化/序列化落盘、无定时器、无优先级/线程变化；lifecycle_verb 仅字符串解析。
  - 可见性变化：实际 10 个 helper 均为 action_wire 子模块的 `pub(super)`，仅 effect_of_action 保持 `pub`（经父模块再导出）（其余函数原本不被外部引用；grep 确认 action_wire/compact_text/scroll_of/button_name/allowed_action/key_code 仅 intents.rs 内部命中）。
  - 风险等级：低。回滚：单个 commit revert（恢复 intents.rs、删除新子模块文件），无状态/数据迁移。
- 尚未完成的增量回归测试（#486 未新增任何 `#[test]`/`#[cfg(test)]`；以下为原建议，宜在后续小 PR 补充，不改搬运边界）：对全部 Action 变体断言 effect_of_action 的 Effect 值（含 None 分支 ButtonUp、DragObject(object<=0)）；对 Op×Target 的所有合法/非法组合断言 action_wire 的 JSON 与错误文案；compact_text 的 Click/Speak/拒绝；scroll_of 合法/缺逗号/非数字；key_code 往返与未知键；button_name 5 个按钮；lifecycle_verb 的 “+”“renew” 等到与 sleep/未列出的 None；allowed_action 在空列表、FillAt/Fill/ScrollAt/Scroll/DblClick 与普通 Op 的 allowed_output 分支。另跑现有行为回归：
  - cargo check --locked --manifest-path kernel/Cargo.toml --all-targets --all-features
  - cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --lib host::intents（#486 未新增测试；现有 5 个 intents 测试据 #486 正文/CI core SUCCESS 通过，本审计未运行 cargo；后续补 golden 表）
  - cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test host_llm --test host_tools（覆盖 effect_of_action 的 llm 符号/工具路径；如测试目标名与本仓略有差异，先用 cargo test --list 核对）
  - 可选更广：npm test（docs/TESTING.md L9）与 --test host_program、--test host_bridge。
- 为什么低耦合：原 8 函数闭包无 Host/ModelRound/Kernel；#486 实际含 3 个只读 `llm::ModelRound` 配置/符号的函数，整体仍无 Host/Kernel/锁/线程/计时；以数据映射为主；所有外部调用点仅 1 个符号（effect_of_action），并保持路径再导出。唯一外部语义依赖是 key_name（#276）与 entries::allowed_output。

### 6.2 候选 B（未占用→被 #484 占用，次选，等 #484 合并或协调）：preroll 纯几何/键/规格计算

- 建议形态：kernel/src/host/preroll.rs 内声明 mod geometry;，新增 kernel/src/host/preroll/geometry.rs；preroll.rs 中 use geometry::*，对 pub 名称 pub use geometry::{key_of, media_feed, FrameGeometry, ...}，对 pub(crate) 名称 pub(crate) use geometry::feed_geometry，以保持 host::preroll::{BlockRequest, PreparedBlock, FrameGeometry, media_feed, key_of, ...} 路径（tests/host_preroll.rs L20 直接导入 preroll::{BlockRequest, PreparedBlock, media_feed}；host/change_watch.rs L18 导入 FrameGeometry）。同样不需要改 host/mod.rs。
- 迁移内容（按基线行号，纯/近纯，共约 350 行）：
  - FrameGeometry L98-113 + impl L115-157（59 行左右；持有 region/scale/dpr/size 等）
  - key_of_parts L717-739、ready_geometry L742-753、expected_ready_geometry L758-769、key_of L774-797（共约 71 行；ReadyKey/Geometry/Format 等类型从父模块经 super 访问）
  - block_of L3602-3609、clean_interaction_text L3612-3615、bucket_of L3617-3623（约 20 行）
  - step_us L3646-3652、live_step L3660-3674、feed_geometry L3677-3680、adapter_scale L3682-3687、media_feed L3692-3749、snapshot_of L3753-3774（共约 114 行；feed_geometry 依赖 contract::config::Scale/Detail/FeedSpec/FeedWindow、media::timeline）
  - capture_region L3782-3801（20 行；只读 SceneState 的 dpr/css_rect/viewport 纯值；也可留到第二批，避免拖入 host::scene 依赖）
  - matches_requested L3805-3808、expected_of L3812-3815、expected_of_rect L3817-3834、round_half_up L3837-3840、to_i32 L3842-3845、to_u32 L3847-3849、snapped L3856-3870、is_reserved L3874-3876、origin_of L3878-3881、rect_of L3883-3887、physical L3890-3893（约 85 行；坐标取整/边界/DPR 语义）
- 不迁移（保留线程/编码/状态机）：EncodePool L476-699、EncodeBatch、线程创建/join、ready_block L802-842（JPEG+Base64 编码依赖 media::codec/编码线程）、run_format/merge_outcomes（Batch 状态/FormatOutcome 协议与编码结果耦合）、PreRoll 结构体与全部 &mut self 方法（L1030-3600）、host_reason（需要 Slot/timeline）。
- 依赖方向：geometry → crate::adapter、crate::contract::config（BlockKind/BlockSpec/FeedSpec/FeedWindow/LatestWindow/Detail/Roi/Scale 等）、crate::media::timeline（FeedSpec/Window/Format/Detail）、crate::roi::Roi、crate::host::scene（仅 capture_region）；父模块类型（PreparedBlock/ReadyKey/Geometry/FrameGeometry 之前的定义）经 super；无 Host/ModelRound/Kernel/Archive、无锁/线程/计时。反向：preroll.rs → geometry 单向；tests/host_preroll.rs、change_watch.rs 只通过父模块再导出访问，路径不变。
- 影响面：kernel/src/host/preroll.rs（约 -350 行 + 模块/再导出）+ 新文件约 400-450 行；不影响 host/mod.rs、Cargo.toml、序列化（ready 缓存键是内存态，不落盘；FeedSpec 仅内存）、线程调度（这一步不移动线程/池，但保留 step_us/live_step 函数的输出与键计算完全一致）。
- 公共 API/行为/序列化/计时风险：
  - 坐标数学（round_half_up、snapped 的 ±1 像素容差、to_i32/to_u32 饱和边界、physical 的 CSS/Device scale 分支）是几何契约（docs/COORDINATES.md §2）；任何浮点/取整顺序变化会影响 capture ROI 与 ready 键命中。
  - media_feed 的窗口优先级（latest > at_ms > range_ms > preroll_ms > 默认 Latest{count:1,max_age_ms:1000}）、未知编码返回 UnknownEncoding（绝不静默丢弃）、max_frames/max_bytes 仅 >0 才 Some——已有测试（preroll.rs L3980-3983 等；tests/host_preroll.rs L940、L1543）。
  - key_of 的 frame key 依赖 frame_generation(frames)、quality、format、scene/interaction（仅 glyph 用 interaction，L789-795）；改动会改变 ReadyStore 命中/预卷行为，但不会改变外部序列化。
  - step_us/live_step 影响 live 采样节奏与 readiness 预算计时（fps 非有限/<=0 → 1；缺省 LIVE_STEP_US）；移动后需与 tests/host_preroll、tests/w4_high_fps、tests/media_sampling、tests/verify_video、tests/encoder_thread_counts 对齐。
  - 回滚：单 commit revert；无持久化/格式迁移。
  - 当前阻塞：kernel/src/host/preroll.rs 自 22:25 被 #484 占用（只改该文件 +18/-26 行，抽取 gc/poll 重复的 FrameMissing 上报 helper）。可等 #484 合并后再开；若提前准备，只能先建新文件但不要改 preroll.rs（否则与 #484 冲突）。建议在 #484 合并后立即执行，并重新核对占用。
- 现有测试证据：preroll.rs tests L3896-4388 覆盖 merge_outcomes 顺序（但 merge 不在迁移范围）、双线程 lane、expected region（the_expected_region_follows_the_css_rectangle_the_host_sends）、交互指纹/语音 span；新模块应新增 key_of 的格式×scene×interaction 表测试、media_feed 每个窗口分支/未知编码/default 测试、expected_of_rect 在 dpr 0.5/1/1.25/1.5/2 与极值/NaN/无穷下的边界测试、snapped 的 ±1/±2 像素与负数 origin 测试、round_half_up 的 0.5 向上/负数测试。运行：
  - cargo check --locked --manifest-path kernel/Cargo.toml --all-targets --all-features
  - cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --lib host::preroll
  - cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test host_preroll --test media_sampling --test w4_high_fps（若测试目标名以此为准）
  - cargo test ... --test verify_video、--test encoder_thread_counts（涉及编码线程与视频案例，按 TESTING.md 要求）
- 为什么低耦合：闭包只含纯几何/规格类型与函数，不依赖 Host/preroll 可变状态；线程/通道/编码池全部留在父模块；外部只经既有 pub 再导出。

### 6.3 候选 C（host/mod.rs 拆分的前置设计，等 #397 #201 #196 合并后）：DevicePump 线程/队列边界 + Voice 控制面

C-1 DevicePump（建议第一个切出的 host/mod.rs 子边界）
- 迁移内容：host/mod.rs L555-738（结构体 DevicePump L557-574、poll_device_into_queue L576-595、impl L597-732、Drop L734-738，约 184 行）到新文件 kernel/src/host/device_pump.rs；host/mod.rs 保留 mod device_pump; pub use device_pump::DevicePump; 以及 Host 内 pump: DevicePump 字段/调用（L1031、L1303、L1314）。旧类型路径 host::DevicePump 通过 pub use 保持；引用者仅 host/mod.rs（grep 全仓只命中 host/mod.rs 的 L557/580/597/637/713/734/1031/1303/1314 与测试 L8436），所以外部影响面为 0。
- 依赖方向（闭合）：device_pump → crate::adapter::{Device, DeviceMessage}、super::StopHandle、std::{sync::{Arc, Mutex, atomic, mpsc}, thread, time::Duration}、PoisonError。无 Host/Config/Kernel/Archive；Host → device_pump 单向。新文件不需要改任何其它模块。
- 公共 API/行为/序列化/计时风险：
  - 线程名 hr-device-pump（L623）与同步原语（Arc<Mutex<VecDeque<DeviceMessage>>> queue、active/stop AtomicBool、kick mpsc::channel、poll_lock Arc<Mutex<()>>、last_poll_now Mutex<Option<u64>>、JoinHandle）保持不变；poll_device_into_queue 必须先拿 poll_lock 再拿 queue 锁（L585-592），不能反转；poll_now 只在 active && 同一 now 重复时直接 drain（L694-707）；普通步进时保持 pump 线程节奏。
  - start(device, wake, interval, idle) 中空闲时阻塞 kick.recv_timeout(idle) 且 stop-drop 需 break（L625-646）；DevicePump::drop 调 shutdown 并 join（L723-737）；启动失败路径 failed() 的 stop=true、thread=None 保持；Host 字段顺序承载 Drop 语义（voice_inbox 先于 pump 等，L932-934 与 L1004/L1031），提取不得重排 Host 字段。
  - 计时/调度：空闲上限、active 轮询间隔、wake.wake() 会直接影响设备收据延迟和 pump 顺序测试；提取是纯代码移动，不改常量/顺序，但必须跑 pump_order_stress（host/mod.rs L8377-8469）。
  - 序列化：无持久化格式；设备请求/消息类型仍来自 adapter。
  - 公共 API：host::DevicePump 名称保留；方法签名不变（start/failed/set_active/poll_now/take/shutdown）。
  - 风险：中低（线程/锁/Drop 语义敏感，但不是状态机语义改动）；约 184 行生产 + 现有测试可原样保留或移到 device_pump.rs 的 cfg(test) 模块（pump_order_stress 使用 HostDeps/ManualClock 等可能需要留 host/mod.rs 或一并引依赖）。
- 前置与回滚：kernel/src/host/mod.rs 当前被 #397、#201、#196 占用（#482 已合并）；必须等它们合并后重新抓占用再开 PR。回滚为单 commit revert（新文件+mod 声明+Host 导入）。
- 验收：cargo check --locked --manifest-path kernel/Cargo.toml --all-targets --all-features；cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --lib host::（含 pump_order_stress）；--test host_loop、--test host_bridge、--test change_watch、--test host_recovery；必要时 --test verify_resident。

C-2 Voice 控制面前置设计（第二阶段，仍保留 Host 方法）
- 边界对象：host/mod.rs L276-430 的 VoiceSendError、VoiceSubmission、VoiceControlShared、VoiceMail、VoiceInbox、VoiceControlHandle、VoiceRetry、ActiveVoice、VoiceAttempt，以及 Host 字段 voice_inbox/voice_state/voice_queue_owner/voice_rounds/voice_retry/pending_voice_payload 与 Host 语音方法（L4319-4918 段：voice_ack、voice_reject_ack、voice_finalize_ack、voice_owner_check、voice_clear_state、voice_latch_stop、voice_apply_stop、voice_consume_control、voice_refusal_code、voice_at_capacity、voice_recipient_busy、voice_retry_allowed、voice_reject_pending_all、voice_reject_front、voice_sync_recipient、report_voice_queued、voice_service_front、voice_service_pending、voice_query、voice_redirect、voice_indication、voice_stop_checkpoint、voice_stop_pending、voice_prune_rounds、voice_commit_in_flight），另涉 estop_with_source 的语音 stop 处理。
- 可先移的类型/纯函数（约 150-200 行 + 已有测试）：VoiceSubmission/VoiceSendError（公共）、VoiceControlShared/VoiceInbox/VoiceControlHandle（锁/邮箱/回执、线程安全入口）、VoiceRetry/ActiveVoice/VoiceAttempt；文件可为 host/voice_control.rs（mod voice_control; pub use voice_control::{VoiceSendError, VoiceSubmission, VoiceControlHandle};）。它们仅用 crate::voice::{VoiceAck, VoiceIndication, VoiceKind, ...}、std mpsc/sync atomics、super::StopHandle；无 Host 依赖。
- 方法（约 600 行）依赖 Host 大量私有字段（rounds、kernel、bridge、voice_state、dispatch_turn、llm 等），第二轮再评估将它们作为 impl Host 块移入子模块（Rust 允许同 crate 子模块 impl Host；子模块可访问 host 父模块的私有字段，但需与 voice.rs/llm/mod 的调用点协调），不要在第一步做。
- 风险：跨线程回执语义（Receipt 的 drop = 未确认，不能盲目重试，L282-295）、Stop 绕过容量、邮箱满返回 MailboxFull、poison 恢复（PoisonError::into_inner）、Host drop 顺序（voice_inbox 必须最先，L932-934）；PR #397 正在修改 pending voice indications 有效性（dsh/voice-pending-ttl-proposal）并同时改 host/mod.rs 与 voice.rs，必须在其合并后重新设计 TTL/状态边界。
- 验收：voice_control 相关 tests（tests/voice_control.rs 40 处、tests/host_llm、tests/verify_resident）；cargo test --lib host:: 与 --test voice_control、--test host_loop。回滚：先只做类型/常量纯移动（可 revert）；Host 方法迁移必须单独 PR/单独 revert。

## 7. 分阶段路线（验收与回滚）

第 1 步（已由 PR #486 实施；后续勿重复开 PR）：候选 A（action-wire 纯映射）。
- 文件：kernel/src/host/intents.rs + 新 kernel/src/host/intents/action_wire.rs；由 PR #486（`refactor/intents-action-wire`）于 22:31:22 开放并占用，等待复核/合入，不要基于旧快照重复开 PR。
- 验收：复核 #486 的 cargo check --all-targets --all-features + lib/集成测试（host_llm、host_tools 等）；git diff 仅两文件、无行为/序列化/时钟变化；如 #486 尚未覆盖所有 Action/Op 分支的纯函数表测试/错误文案 golden，在合入前或后续小 PR 增量补充（不改变本次搬运边界）。
- 回滚：git revert 单提交；无数据/flag 残留。

第 1b 步（紧随其后、小 PR，若 #484 已合并）：候选 B（preroll geometry 纯计算）。
- 文件：kernel/src/host/preroll.rs + 新 kernel/src/host/preroll/geometry.rs；同样不动 host/mod.rs。若 #484 仍未合并，先不写 preroll.rs（可与 #484 作者协调 rebase 顺序或在 A 已由 #486 实施的情况下直接做 B）。
- 验收：列出的 preroll 单元/集成测试 + 所有 pub 路径保持不变（FrameGeometry/key_of/media_feed/feed_geometry）；几何浮点/边界表测试；pump/线程池未移动；diff 仅两文件（若含测试新增）。
- 回滚：单 commit revert。

第 2 步（等 #248 合并；测试脚手架与生产分离）：
- PR 2a（纯移动）：把 host/testing.rs 的 pub mod perf（L751-5457，4,707 行）移到 kernel/src/host/testing/perf.rs（在 testing.rs 中 pub mod perf;；无需改 host/mod.rs），保持所有 pub 名称和 tests/examples 路径；单独跑 tests/perf_host、tests/perf_host_path、examples/bench_host、examples/scoped_desktop、cargo check --all-targets --all-features。回滚 revert。
- PR 2b（行为/构建配置单独评审）：如决定将 perf 从默认构建移出，新增可选 feature（例如 host-perf，名称需与维护者定）并给 perf 模块加 cfg(any(test, feature = host-perf))；同步在 kernel/Cargo.toml 为 tests/perf_host.rs、tests/perf_host_path.rs、examples/bench_host.rs 等加 required-features（Cargo.toml 当前 47/48 个开放 PR 中未被占用，但动工前复核；矩阵测试目标也需相应 cfg/required-features），保证 --all-features 或 npm 脚本不会静默跳过。注意不能把 RecordingDevice 也门控：audio_request_cli.rs L20/L356 与 voice_query_cli.rs L20/L471 的生产 operator 模式在用，要么保留其始终可用，要么把这两个离线模拟模式改为显式 feature/自行模块化（单独设计，不在纯移动 PR 中改行为）。

第 3 步（等 #397/#201/#196 合并且占用清零）：host/mod.rs 拆分（逐个可逆 PR）。
- PR 3a：候选 C-1 DevicePump 提取（host/device_pump.rs），验收 pump_order_stress/host_loop/host_bridge/change_watch + 全库 check；回滚 revert。动工前重新抓占用（#482 已合并，可能还有新 PR 碰 host/mod.rs）。
- PR 3b（设计先行）：Voice 控制面只移类型/VoiceControlHandle/VoiceInbox 等到 host/voice_control.rs，写设计说明（TTL 与 #397 的关系、Host 字段 Drop 顺序、锁顺序、回执 drop 语义）；Host 方法后续再分批（voice indication/query 服务、voice admission/stop、voice rounds），每批一个 PR + 回归。
- PR 3c（可评估）：Host 其余边界——候选源 CandidateFeed（L803-930 + L6308-7122 + L6512-6902 等，约 500+ 行，纯状态机但依赖 bridge/frames/bus）；预算/用量字段；archive/SQL 相关整体（sqlite feature 下，占 Host 大半方法，建议先放入独立的 host/archive_ops 模块文件而不是拆 Host）。同时审计新出现的 host/model_text.rs（#482 引入，171 行；是直接派发文本回传 Host 的新边界）与 host/audit_index.rs 测试外移（#479 模式）可作为命名/目录约定参考。

第 4 步（何时评估 workspace 多 crate）：
- 触发条件（全部满足才评审，而非按时间）：(1) 候选 A/B 与至少两个 host 子边界已稳定落地并经一到两个发布周期，无行为回退；(2) 拟拆仓库的边界在源码层无环（尤其不能含 Host、harness/history/triggers、llm/intents 的闭环）；(3) 公共 API/落盘格式/配置 JSON/事件名冻结且有外部消费者清单；(4) 测试钩子已从生产 API 分离（doc(hidden) 测试钩子改为 feature-gated 或移到测试支持包）；(5) CI 能可靠运行拆 crate 后的全部测试与示例（目前 kernel/tests 262 个文件直接链接普通库、[dev-dependencies] 为空，是迁移的硬约束）。
- 即使满足，首选也只是把“唯一的纯计算 crate”作为试验（例如 preroll geometry/action-wire，小、无状态、无 I/O），绝不要先拆 Host/history/triggers/harness；因为 Feature 统一（默认 features 经 browser-host 带入 sqlite 与图像依赖）、serde 版本/类型跨 crate 可见性、循环依赖与 88 字段 Host 的私有可见性会把简单重构变成公共 API 重新设计。

## 8. 为什么不应先做 Cargo 多 crate / 一次搬空 Host

1. 开放 PR 仍在高频触碰所有大文件：22:30 快照 host/mod.rs 3 个开放 PR（#397 #201 #196；#482 刚合并）、history.rs 2 个、config.rs 2 个、preroll.rs 1 个、testing.rs 1 个、harness.rs 1 个、llm.rs 1 个、assembly.rs 1 个、device_bridge.rs+triggers.rs 1 个、macro_host.rs 1 个；一次搬空会与几乎所有在途 PR 冲突，并破坏其他代理的交付分支。
2. 模块级环（C1/C2）使 Cargo crate 边界无法直接落地：Host ↔ 子模块、harness/history/triggers 的互导需要先把接口重设计为纯类型/回调，否则 cargo 会报循环依赖或强迫大规模 trait 抽象与公共 API 变化。
3. Host 是单写者核心（host/mod.rs L1-10 文档声明：scheduler driver、never blocks、单一写者），88 字段（14 个 sqlite 条件）、104 个 pub 方法、104 处 cfg sqlite，且有字段 Drop 顺序语义（L932-934）与大量锁/Drop/线程约束（DevicePump、voice_inbox、Writer、EncodePool）；一次搬迁无法用小 diff 证明等价，回归面覆盖 223 个逆向依赖文件。
4. 测试依赖形态：kernel/tests 262 个 .rs、224,555 行（含空行；非空 214,053）直接链接普通库；无 [dev-dependencies]；测试钩子（doc(hidden)）与 perf 脚手架、RecordingDevice 都在普通库/生产 CLI；拆 crate 会改动公开可见性/feature 组合，可能破坏集成测试而需要重写大量测试导入。docs/TESTING.md 的 --all-features 矩阵也依赖单一清单。
5. 收益有限：纯计算/协议边界（候选 A/B）留在同 crate 的文件/子模块内已能降低单文件复杂度、明确所有权、便于独立测试与后续移动；多 crate 带来的编译隔离/复用收益在引用方仅 kernel 自己时并不显著，成本（版本、发布、Feature 统一、public API 审批）更高。

## 9. 证据局限与复核清单

- 未运行 cargo build/test；所有“进入正常构建”“未占用”等结论来自 kernel/Cargo.toml、lib.rs/host/mod.rs 模块声明、#[cfg] 属性与 gh pr view 文件列表的静态事实；实际编译可在下一 PR 中验证。
- 行号以 1cdec06 基线为准；审计期间 main 已前进到 e64a8c7，其中 #482 改动 host/mod.rs、host/llm.rs 并新增 host/model_text.rs（行号位移见 §2.2）；实施前请以最新 main 重新定位符号。
- 占用快照时效性极短：22:10 的 44 PR → 22:23 的 47 → 22:25/30 的 48；#484 已在 22:25 占用 preroll.rs，22:31:22 开放的 #486 已占用 intents.rs 并实施候选 A（复核时 53 个开放 PR）；动工前必须重新执行 gh pr list/gh pr view（并检查分支 head 是否移动）再选候选。
- 逆向依赖计数是正则/代码剥离后的量级数据：通用词（Host、Clock、Trigger 等）可能包含同名类型/注释之外的非直接引用；具体调用点已在各节给出可核对的 file:line 样本。
- 自动扫描的临时输入不属于仓库交付，未随 PR 提交；本文关键数字与行区间可用 `git show 1cdec06:<path>` 与静态扫描复核。复核发现的数字/口径问题已按独立复核意见修正（12 文件合计 50,178 行、Host 88 字段、tests 总行 224,555 等）。
- 本文件不修改任何既有文档；docs/ARCHITECTURE.md 仍是上位架构概览，本文件只补充第二阶段模块边界审计证据与提取建议。

## 10. 补审：host/model_text.rs（2026-12-31 快照，main `4215710`）

本节补充 §2.2 / §6.3 / §7 第 3c 步提出的“审计新出现的 `host/model_text.rs`”事项；前 9 节的 `1cdec06` 基线数字与占用快照保持不变，不重写历史结论。

### 10.1 事实与引用（静态阅读）

- `kernel/src/host/model_text.rs` 共 171 行（160 非空行），由 #482 拆出；`host/mod.rs:25` 为私有 `mod model_text;`，`host/mod.rs:26` 再导出 `pub use model_text::{ModelTextError, ModelTextReceipt};`，`kernel/src/lib.rs:18` 为 `pub mod host;`，因此这两个类型属于公开 API 面（稳定级别待 P2-1/D-03）。
- 依赖面窄：`super::llm::{MAX_OUTPUT_TEXT, ModelRound}`、`super::round::RoundId`、`crate::{Handle, inference::Protocol, prompt::CachePoint}`、`serde_json::Value`、`std::sync::mpsc::{Receiver, SyncSender}`；文件内未检索到 `thread::`、`Arc<`、`Mutex`、`std::fs`、`std::net`、`sqlite` 或 `tokio` 引用。无显式锁、无文件/网络 I/O、无持久化、无权限判断。
- 类型与逻辑：公开 `ModelTextReceipt { source, round, result }` 与 `ModelTextError::{NoBranch, NoText, Incomplete, NotPlainText, Ambiguous}`；内部 `Pending { sender, opening }` + `Opening::{None, Message(Option<String>), Conflict}` 只跟踪消息边界，`added()` 仅处理 `type=message` 的 `ItemAdded`，非法 id 或已有输出时置 `Conflict`；`committed()` 依次检查分支存在、`Protocol::Functions` 且 `next_effect_id == 0`、流文本未截断、非 `Conflict`、输出切片不下溢、逐项角色/refusal/status/内容类型与 `MAX_OUTPUT_TEXT` 预算、流式与完成消息一致性，最后要求非空白文本；`publish()` 用 `try_send` 发送一次，不阻塞 Host。
- 接线路径：`Host::deliver_with_model_text`（`host/mod.rs:4312`）→ `deliver_inner` 为直接 `Target::Llm` 轮创建容量 1 的 `sync_channel`（`host/mod.rs:4373`）并调用 `dispatch_with_text`（`4374`）→ 构造 `ModelTextReceipt` 推入返回列表（`4375`）；`dispatch_with_text` 位于 `host/mod.rs:7718`，`text_reply` 参数在 `7723` 传入，`7775` 将 `Pending::new` 存入轮状态；`host/round.rs:259` 仅保存 `Option<Box<model_text::Pending>>`；轮完成时 `host/llm.rs:2174` 取出并 `publish`。调用方示例：`examples/duplex_playback/main.rs:121`、`examples/duplex_playback/latest.rs:117`（#569 新增）、`examples/duplex_intent/main.rs:156`。
- 既有测试（`4215710`）：`kernel/tests/host_llm.rs` 的 5 个 `model_text_receipts_*` 测试（`6421`、`6456`、`6502`、`6524`、`6549`）与 `kernel/tests/notice_tests/handoff.rs:131` 的 `model_text_receipt_waits_for_publication_and_observes_revocation`；覆盖继承轮绑定、提交后才发布、`NoBranch`、中止/未提交不发布、仅直接轮有回执、交错完成不串线、流式/完成不一致/超预算/拒答/空白等表驱动场景。开放 PR #574（仅测试，尚未合入）另提议补充非法/缺失 opening id、非 `Functions` 协议、角色/refusal 等等价边界行，不计入本快照结论。

### 10.2 边界评估

- **结论**：`host/model_text.rs` 已是职责单一、依赖窄且无环的“轮内纯文本回执”边界，不属于 §6 的待提取候选，不需要再拆或移动；保持现状等待 API 政策（#555 草案）决定公开类型分类。
- 单向依赖：`model_text` 只读取 `ModelRound`/`CachePoint`/`RoundId` 等数据并通过通道回传结果，不回写 Host 状态、不参与调度/归档/锁顺序；`Pending` 随轮持有，轮中止时未发布即被丢弃，接收端断开表示没有确认提交；分支缺失等提交前拒绝则发布对应错误后结束（既有测试覆盖）。
- 风险提示：`ModelTextReceipt` 字段与 `ModelTextError` 枚举是公开 API，可见性/兼容政策未决，不应在边界审计 PR 中改动；`try_send` 容量固定为 1，丢弃接收端不会取消轮或改写归档。若未来要支持 `Compact`/`Symbols` 或工具输出回传，属于行为与兼容决策，需独立 PR、测试与独立复核，不是纯提取。

### 10.3 占用与后续

- 2026-12-31 核对：本文件未被开放 PR 占用；`kernel/src/host/model_text.rs` 未被占用；`kernel/tests/host_llm.rs` 由开放 PR #574（上述测试补充）占用；`host/round.rs` 由 #528 占用；`host/mod.rs` 仍由 #397/#201/#196 占用。占用变化快，动工时需重抓。
- 后续：无需为该文件开生产代码改动；测试补充走既有 `host_llm.rs` 家族（见 #574）。本节为纯文档增量，回滚仅需删除本节；事实基于 main `4215710` 的静态阅读与检索，未运行测试/Clippy，行号仅对该提交有效，后续请按符号名定位。
