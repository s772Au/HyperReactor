# 宿主：模型轮（T05）

本文说明 `kernel/src/host/` 里模型轮的实现：输入组装、传输流、三种协议的处理、意图到内核的映射、提交与结束、失败与取消、预算降级、时延与事件。契约来源是 `docs/ARCHITECTURE.md` 第 6、8、9 节，`docs/HOST.md`（T04 的宿主骨架）、`docs/PROTOCOLS.md`（解析器）、`docs/TRANSPORT.md`（传输）、`docs/BUDGET.md`（预算）与 `docs/OBSERVABILITY.md`（时延事件/汇总口径）。

代码位置：

| 文件 | 内容 |
|---|---|
| `host/assembly.rs` | 输入组装：后缀块、工具目录、模型参数、路由与能力协商、预算估算与降级 |
| `host/llm.rs` | 轮次执行器：轮次状态、传输泵、解析、收集、提交、失败与取消、时延与事件 |
| `host/intents.rs` | 意图到内核的映射：效果、屏障、tg、信号、调用、回复、宏、程序 |
| `kernel/tests/host_llm.rs` | 端到端测试（脚本化传输 + 记录型设备） |

## 1. 轮次阶段

```
Preparing（组装）→ Executing（传输流）→ Draining（效果排空）→ Committing（提交）→ 结束
```

- **Preparing**：`assembly::assemble` 用配置快照与已准备好的采集块生成 `transport::ModelRequest`。组装失败（缺帧、越预算、无配方）时本轮以原因失败，不发请求。
- **Executing**：`Kernel::open_stream` 打开内核流，传输层在独立线程上产出事件，并通过宿主交给它的 `EventSink` 直接送达（见下）；宿主每步对每轮做一次有界排空（`StreamDrain`），解析出的意图立即处理，随后 `dispatch_effects` 把就绪作业交给设备桥。
- **Draining**：传输已终止（或模型发出 `end`）。屏障放行、剩余意图重放，直到内核里本轮全部调用终结。
- **Committing**：`close_stream` → `collect_stream` 拿回 `Turn`，执行仍在排队的意图（只有 `new self`），等调用回复，然后 `commit_branch` → `finish(turn, decision)`。

**需要 Turn 的意图在流中执行。** `Kernel::open_stream` 消耗 `Turn`，但 T03c 的 `Kernel::take_stream_turn` / `restore_stream_turn` 让宿主把 Turn 临时取出来：每条封口的意图（管理语言、回复、信号、调用、程序、Any/Track）取回 Turn、执行、再归还。取走期间内核拒绝新的提交与一切收尾步骤，宿主是唯一写入者，中间不插入别的动作。撤权、停发射、授权类命令因此立即生效，其后的效果按新权限校验；`new self` 是唯一仍等提交阶段的命令——它从本轮提交的分支创建实例。效果不受影响：它们在封口时立刻进内核。

**归还失败。** 内核拒绝归还（`Mismatch`，或流已不在）时宿主不静默：取消传输、撤回本轮未开始的 act、释放按住的输入、把轮次以原因结束，并把被拒的 Turn 交回轮次表。

**断流时剩下的意图仍然执行。** 中止时，只要内核流里没有未下发的票据，宿主就 `close_stream` + `collect_stream` 把 Turn 取回来，按封口顺序执行还在排队的意图，再以失败收尾；只有内核流必须 `abort_stream`（有未下发票据）时，这些意图才无法执行，此时每一条都发 `intent.refused` 事件说明原因，绝不静默丢弃。

**常驻循环不会睡在自己的工作上。** 一个能自己推进的轮次（可以收流的排空、可以提交的提交）在 `Host::next_wake_us` 里给出下一个瞬间；程序回复一次调用时唤醒循环；传输事件由发送端唤醒。

**同一 `step` 内推进 clean 模型轮（Phase15 候选，全在途轮均 clean 才成立）。** `Host::step_inner` 在正常调度和 `drive` 之后，若此刻没有到期且可启动的 Trigger/handle（`has_startable_due_item_skipping` 为假），且**全部**在途模型轮均满足 clean immediate guard（列表非空；状态仅 Draining/Committing；非 aborted、非 turn/cancel-token cancelled；`calls`、`pending_calls`、`pending_macros`、`held`、`barrier`、`deferred`、`after_deferred` 全空；内核调用 settled 且 `can_advance(kernel)` 为真），则允许最多 **2 个有界额外 pass**：它们仍在同一 `Host::step(now)` 内，每个 pass 照常执行循环头的停止/语音检查、`prune_deferred`、调度和完整的 `drive`。因此这些 clean 轮的 Draining→`collect`→Committing→`commit`→Done 在同一 `now` 完成，不再由 `next_wake_us` 提供 `now + 1`；`round.committed` 等报告事件的时间戳相应提前到本次 `now`。

**混合在途轮不获得 Phase15 额外 pass（既有 due/idle 多 pass 不变）。** 这里限定的是 Phase15 新增的 extra pass，不是“每 step 每轮只泵一次”的承诺：既有 `step_inner` 因到期可启动项或既有 idle 重试逻辑，本来就可以在同一 step 内运行多个 pass；每个 pass 的 `drive` 都会 `llm::pump` 各在途轮，并按原规则让该轮做一次有界排空或状态推进，所以同一 step 内同一轮可能被泵多次——这是既有行为，Phase15 没有改变。Phase15 的 extra pass 只在 `llm_rounds` 非空且**所有**在途轮均 clean、并且此刻没有到期可启动项（`has_startable_due_item_skipping` 为假）时追加，最多 2 个。只要存在任意 Streaming/积压流轮、等待 tool/device/宏调用、held/barrier、aborted 或其他 non-clean 轮，guard 就为假，**不追加这些 extra pass**，保持既有路径：该 step 的每个原有 pass/drive 仍按原规则逐轮泵。因而本 step 才由 Streaming 转为 Draining 的 clean companion 不会在 mixed step 被 extra pass 收流/提交（旧路径要等 `next_wake_us` 的下一 step 或既有后续 pass）；**step 入口已经是 Draining/Committing 的轮不受此限：它们仍按旧首 pass 的 `llm::pump` 规则可 collect（Draining→Committing）或 commit（Committing→Done）一次；若既有 due/idle 多 pass 发生，也可能继续按旧规则推进。** 禁止用“至少一个 round 可立即推进”的存在量词替代 Phase15 extra pass 的 all-clean guard，因为 extra pass 的 `drive`/`llm::pump` 会遍历所有轮，会提前排空另一轮的第二批或提前下发其封口动作。

**公平与优先级：** Phase15 extra pass 只在没有 startable due trigger 时发生；有到期可启动项时走原有调度的既有多 pass（其中每个 pass/drive 可按旧规则再次泵各轮）。所有在途轮均 clean 且非空时，新增 extra pass 每 pass 仍一次遍历全部在途轮，最多 2 个、有界；不删 sleep、不改阈值、不改变公开 `step` 签名/返回值。

**通知直达（`EventSink`）。** 传输层没有转发线程。`ModelTransport::stream_into(req, cancel, sink)` 拿到宿主建的 `EventSink`：发送前把积压计数加一，发送后唤醒宿主；最后一份 sink 被销毁时通道关闭、置 `closed`、再唤醒一次（按引用计数判断最后一份，所以 `stream()` 返回时不会误报关闭）。`ModelRound` 的队列就是传输层自己的通道，`backlog` / `closed` 的语义与有转发线程时相同。`ModelTransport::stream(req, cancel)` 仍给只收集事件的调用方用（不计数的默认实现）。`EventSink` 取代了裸 `Sender`：传输实现里不再有裸发送点，漏掉一处就编译不过。

**PHASE125/Round125 普通LLM轮次上游有界队列。** `host/llm.rs` 的普通（非宏）模型轮也改用 `EventSink::new_bounded` 非阻塞 `sync_channel + try_send`（不阻塞 Host/producer，无自死锁）；内置策略常量 `llm::NORMAL_MODEL_EVENT_QUEUE_CAPACITY=8192` 事件、`NORMAL_MODEL_EVENT_QUEUE_MAX_EVENT_BYTES=4MiB` 单事件载荷、`NORMAL_MODEL_EVENT_QUEUE_MAX_BYTES=8MiB` 排队payload字节和。HTTP默认`PumpOptions::max_stream_bytes=4MiB`原始SSE，正常合法HTTP响应fit预算；这是有意行为变化：此前Manual/Scripted可无界发出的超大/超多普通响应，现在上游拒绝并failclosed（非静默截断）。`ChannelSource::with_bounded_accounting` 取走事件时释放其payload bytes；`DrainBatch.overflowed`+closed时Host固定 `round.aborted reason="the model transport event queue overflowed its bounded upstream capacity; the step response is incomplete"`，取消/`Dropped`清理；不把未完整模型输出提交为成功，既有abort语义仍会执行已完整封口的管理类意图，已派发效果不撤回；无自动retry。正常完成、取消、deadline、closed-without-terminal旧reason、重试路径不变；测试见host_stream/transport。

**PHASE126/Round126 普通LLM per-Host全局accepted payload预算。** 上段per-stream队列之外，同一Host的**所有普通（非宏）LLM transports streams**共享独立 `llm::NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES=12MiB(12582912 bytes)`；macro仍用其独立12MiB pool；自G-Integration-4起两池同时记入同一个`HostAcceptedPayloadBudget`总账本（子池常量/上限不变，见下段）。选12MiB=单stream queued上限8MiB+4MiB peer headroom，且让两个各自合法(<8MiB accepted)的stream能真实争用（global须<16MiB）；HTTP raw4MiB仍远低于。`ChannelSource::with_global_payload_budget`在单线程Host drain每次实际取到event时按同一`event_payload_size`（含terminal usage/error payload）经`HostAcceptedPayloadBudget::try_charge(PayloadPool::Normal, …)`同时预留normal子池与Host总账（同一临界区，原子成功/零提交），成功后字节一直计入本stream的budget_reserved；per-stream8192/4MiB/8MiB queued caps原样执行。若下一次event会令Host reserved>12MiB：该event不交付parser、不charge、source标`budget_exceeded`并关闭本drain；Host固定typed `round.aborted reason="the model response exceeded the host-wide normal model accepted payload budget (12582912 bytes)"`，取消token/清stream；不把未完整或未交给parser的模型输出提交为成功，既有abort语义仍会执行已完整封口的管理类意图，已派发效果不撤回；无自动retry；其它并发normal rounds保留自身reservation继续完成。成功Completed/Failed/Cancelled/parser failure/协议错误、upstream overflow/disconnect、取消/超时/撤权/急停及所有`abort`清理路径释放该stream reservation（`ChannelSource::take_budget_reserved` atomic subtract，success terminal在pump中释放，abort重复调用幂等）；后续/新Trigger round可重新用全池。行为变化披露：Round125允许单个normal stream累计accepted>12MiB（只限瞬时queue8MiB），现在累计超Host pool会typed failclosed，不静默截断。PHASE126本段范围仅每Host普通模型流accepted payload（不含macro独立pool/其它transport生产者分配；G-Integration-4总账本把macro池同时记入，见下段）；非进程全局/不持久化；upstream EventSink producer先构造大event仍残余。测试macro_deps新增normal_model_global_payload_budget_*（真实并发Trigger/ManualTransport）。

**G-Integration-4 Host accepted-payload 总账本/单一总界（additive）。** per-Host `host::payload_budget::HostAcceptedPayloadBudget` 把既有 normal 12MiB pool 与 macro 12MiB pool 同时记入同一账本并新增总界 `HOST_ACCEPTED_PAYLOAD_MAX_BYTES=24MiB(25165824 bytes)`（编译期断言=normal12+macro12；默认总界严格等于两池之和，故总门永不先于子池命中，既有合法混合与旧 reason/detail 字节不变）。每次 accepted：normal 在 `ChannelSource::with_global_payload_budget(..., Arc<HostAcceptedPayloadBudget>)` 取到 event 时以 `try_charge(PayloadPool::Normal, event_payload_size)`，macro 在 `poll_pending_models` 非终态 event 时以 `try_charge(PayloadPool::Macro, payload_bytes)`；同一临界区先查子池、再查总门，两者都过才同时计入 pool+total，任一拒绝零提交（该 event 不 charge/不交付 parser；offender 既有预留照旧释放，peer 不动）。释放与旧路径同一函数同一时刻 pool+total 同减、once：normal `take_budget_reserved`→`release(Normal)`（成功 Completed/Failed/Cancelled/parser/协议、overflow/disconnect、取消/超时/撤权/急停/abort），macro `dispose_pending_model`/`cancel_ids`→`release(Macro)`（成功/失败/取消/超时/断连/清接收端）。无新 HostConfig 字段/环境开关；24MiB 内置常量，`HostAcceptedPayloadBudget::with_limits`/`Host::set_accepted_payload_budget_for_test` 仅测试用且每项 limit 被 clamp ≤内置上限（只能更严）；setter 在仍有活动 ModelRound（其 ChannelSource 已捕获旧 ledger Arc）、旧 ledger 不是唯一 owner、或旧/新 ledger 非 idle 时 panic 拒绝替换，绝不会静默拆账/超新上限（无 live stream 时仍可注入更小上限供集成测试）。`intents::give_back` 的 turn-Mismatch defensive 分支在 `fail_round` 前也经同一个 `release_normal_payload_budget`/`take_budget_reserved` 归还本流 normal reservation（once，正常同 turn 归还路径不释放，仍由终态/abort 释放）。只读观测：`Host::{accepted_payload_reserved, normal_model_payload_reserved, macro_model_payload_reserved}` 与 `payload_budget_snapshot()`（JSON `{"total":{"reserved","limit"},"normal":{...},"macro":{...}}`，读取时 `total==normal+macro`）。拒绝回执为 additive `payload_budget:{"scope":"normal_pool"|"macro_pool"|"host_total","limit_bytes":N}`，仅出现在预算拒绝的 `round.aborted`（normal 侧及直接 macro caller 侧）与 `macro.finished`（`macro_pool`/`host_total`）；旧 `reason`/`StepError::Failed.detail` 精确字符串与事件既有字段不改，不回显 payload、无自动重试。范围诚实：只覆盖 Host 已从 transport queue 取到/accepted 的模型流 payload gross 字节（normal 的 `event_payload_size` 含 terminal usage/error；macro 的共享池只计非终态、终态 usage/error 仍只过单事件1MiB 上限），不含上游每流排队 N×8MiB(normal)/×9MiB(macro)、生产者分配、parser/round副本、gross 重复计及 RSS/进程/跨Host；Program 不是 accepted-payload 生产者，故不在两池内；今后新模型流必须经 `try_charge` 选 `PayloadPool` 否则契约不成立。非持久化：每个新 Host 账本从0开始，不重放旧 in-flight。测试 `macro_deps.rs` 新增 `accepted_payload_total_ledger_*`。

**有界排空（`StreamDrain`）。** 一轮流的队列由 `ModelRound::queue`（`ChannelSource`，包住传输层的通道与积压计数）和 `ModelRound::drain`（`StreamDrain`）持有，契约见 `docs/STREAM-DRAIN.md`。一次调用按到达顺序把事件交给解析器，序号由 drain 给出，直到以下之一成立：解析器封口了一条指令（立即返回，这一步里 `dispatch_effects` 就把它交给设备）；传输终止、失败或取消；达到上限（256 个事件、1 MiB、2 ms）且队列里还有事件；队列空；源关闭。有事件时至少取一个，所以一路流不会停摆；未封口的参数片段留在解析器里，下一次接着喂。上限只决定“何时停”，不丢事件。

- **时间上限从调用时刻起算**（`round.drain.now_us()`），不传步骤开头的 `now`（指南 5.2 的陷阱）。drain 的时钟是宿主自己的 `Clock` 对象，时间上限量的是**这个时钟两次读数之差**，不是系统时间：`run()` 配 `MonotonicClock` 时它就是真实单调时间，上限照常生效；注入时钟冻结时（测试里的 `ManualClock` 不推进）读数之差恒为 0，上限永远不触发，真实时间过去多久都无关，由事件数与字节数负责有界；注入时钟若按真实时间推进，上限照常生效。`step(now)` 传入的 `now` 不参与时间上限。
- **公平（既有规则）**：每个 `drive` pass 的 `llm::pump` 对每个在途轮按原规则做一次有界排空或状态推进，各轮之间轮转；`dispatch_effects` 留在 `pump_round` 里，轮次 B 封口的动作在它封口的那一步就交给设备。既有 due/idle 多 pass 可在同一 step 内多次 `drive`/`pump`，因此“每 step 每轮仅一次”不是承诺。**Phase15 的变更仅限上述 all-clean 收尾：** 仅当在途轮列表非空且所有轮均为 clean Draining/Committing、且没有到期可启动项时，`step_inner` 才在既有 pass 之外追加最多 2 个完整 pass 推进内部 collect/commit；只要有一轮仍在 Streaming（有积压或未终止）或有 tool/effect/宏/held/barrier/aborted/blocked 等 non-clean 轮，guard 为假，**不追加 extra pass**，既有 due/idle 多 pass 与每次 drive/pump 的逐轮规则保持不变。
- **关闭**：发送端在最后一份 sink 销毁时置 `closed` 并唤醒；drain 第一次观察到关闭时再唤醒一次（重复唤醒无害）。`batch.closed` 且仍在 `Streaming` 时按原原因 `abort`。
- **字段名**：接入指南把队列字段叫 `source`；`ModelRound` 已用 `source` 表示 Trigger，所以这里叫 `queue`。

**没接的标志与后果。** `pump_round` 只读 `DrainBatch` 的 `closed`；`truncated_by`、`overflowed`、`sealed` 与 `backlog` 都丢弃。

- `truncated_by`：被上限截断的一批只是提前返回，剩下的事件留在队列里，`can_advance` 仍为真、`next_wake_us` 给出 `now + 1`，下一步接着取——不丢事件，代价是宿主不记录是哪个上限截断的（没有事件、没有计数）。调参时要看，只能临时加日志。 **只要存在任何 Streaming/积压轮（包括被截断的这一类），all-clean guard 必为假，所以不会在同一 `step` 追加 extra pass 排空它的第二批或提前下发封口动作。**
- `overflowed`：传输层的通道是**无界**的 `mpsc::channel()`，不会因为满而丢事件，所以溢出标志恒为假、没有接。代价是队列没有内存上界：一个产出速度长期快于宿主排空速度的传输会让队列一直增长（排空上限只限制每步取多少，不限制队列长度）。若将来换成有界队列并开始丢事件，宿主今天看不到：解析器会少一段片段，轮次要么一直等不到封口，要么在流关闭时按“the transport closed without a terminal event”结束。届时必须把标志接到事件上。
- `sealed`：drain 记下的封口标识（事件序号、意图序号、条数、调用号）。宿主在 sink 里自己判断封口并返回 `Signal::Sealed`，批里的这个标识没有再读；`EventOutcome` 记的是这一批封口的意图、失败原因与终止标志，不含它。

## 2. 输入组装

后缀按配方（`prompt::Recipe::blocks`）的顺序拼装，配方由内核按配置快照生成（`Kernel::bind_config_prompt`）：

| 块 | 来源 | 缺失时 |
|---|---|---|
| `Text` | 配置文本 | — |
| `Feed(Frames)`（图像 / 视频块与 `capture.feeds`） | 宿主已准备的块（`Host::prepared_mut()`） | 在块位置写一条 `[host] feed N: no frame in the requested window` 文本，其余块照常保留；无任何观察时才以 `NoObservation` 失败 |
| `Feed(Text)`（动作回执 / SQL / 程序输出） | 回执块读内核回执缓冲；SQL 与程序输出在本基线没有接线，贡献空串 | 贡献空串，不编造。**文本形状 Feed 一律按文本处理**：不参与 image/video/audio 能力判定，不因 `image=false` 被记 unsupported/omitted，也不受 `params.on_unsupported=reject` 影响；非空回执是合法观察 |
| `Feed(Audio)` | 宿主准备的 `PreparedSample::Audio` 片段；路由声明 `audio` 能力时发送 | 不支持或未准备时写说明（不支持由能力协商决定，未准备写 no audio）；唯一观察缺失时失败。**真实文件切片（Phase48–49）**：`media::audio::AudioFileProducer::capture` 有界读取实际 RIFF/WAVE 文件，支持PCM、WAVE_FORMAT_EXTENSIBLE PCM、经典/extensible IEEE float32（有限[-1,1]，非无损量化到PCM16；NaN/Inf/越界typed拒绝），并规范化为PCM16 WAVE data URL，`CapturedAudio::prepared_block` + `Host::stage_captured_audio` 进入既有正式 staged 路径。**Phase52另增有界本地`media::audio_stream::AudioFileStream`，可逐frame-aligned chunk读取同一真实WAVE文件并各经正式stage/request；仍是本地文件chunk，不是麦克风、实时硬件/播放节奏或全双工。仍无麦克风采集、音频预卷、ASR、实时播放节奏或全双工语音**；该生产者不是 live voice。 |
| `Timing` | 内核按当前 Trigger 配置快照的调度状态与本轮路由桶的统计生成（见下） | — |
| `Tools` | 内核按 `input.tools.tail` 与 `tools` 块从宿主工具目录取 | 目录里没有的名字不产生要约 |

- **工具**：核心目录是 `harness::schema()`（tg）加上统一命令模式的全部操作（`assembly::core_tools()`），按 `input.tools.core` 携带；尾部工具由宿主目录提供。`assembly::install_action_tools` 把内核的每个动作入口注册成目录项，Trigger 用 `input.tools.tail` 声明本轮允许的动作——**内核只接受配方要约过的动作**。Functions 的每个工具 `parameters` 顶层都必须是对象 schema；其中 `edit` 以必需的单属性 `ops`（对象数组）描述规范 `Edit` 操作数组，其 tool description、`ops`/items description 与 items `examples` 显式给出三种单键形状 `{"Keep":N}`、`{"Delete":N}`、`{"Edit":[N,"text"]}`（N 正整数、恰一键、键名大小写精确、Edit为`[N,文本]`，不是`{"op":"Keep"}`包装）；这些只是标准注解，不加 `oneOf`/`anyOf`、不改结构或校验。`parser::command_for_tool` 仅对工具名 `edit` 且参数恰为 `{"ops":[…]}` 解开该包装后复用原 canonical 校验。旧的原始数组工具参数与显式 `{"edit":[…]}` 命令仍兼容，校验规则不变；详见 `docs/PROTOCOLS.md` §3.3。
- **模型参数**：`inference.model` / `provider` / `max_output` 来自配置快照，缺省回落到 `HostConfig.model`；`effort`、协议与 `instructions` 来自内核的推理档位（`ModelRequest.instructions` 承载 Compact / Symbols 的协议指令，`transport::request::build_body` 写入请求体）。`tool_choice` 同样传给选定传输。
- **前缀**：`assembly::prefix` 为新实例绑定一个空的不可变前缀（核心工具 + 协议）。`context.follow` 为真时，提交后的检查点成为后续轮次的前缀。
- **前缀与协议同源**：`recipe.protocol()` 读前缀的协议，指令、解析器、工具菜单与符号布局都取自同一份绑定，所以已绑定实例不能通过 `set inference.protocol` 换协议。`set` 被字段变更类别 `immutable` 拒绝，原配置、版本、配方、事件与未决定状态不变，在途轮次继续用旧 recipe。要使用别的协议，需创建绑定到协议匹配前缀的新实例（如宿主注册新实例，或以 `copy`/`new` 一个已有兼容协议前缀的 Trigger；不继承兼容前缀的补丁会被 `check_config_binding` 以 `BindError::Protocol` 拒绝）。新实例的首个真实 `ModelRequest` 才使用新协议的指令、菜单与解析器。

### 缺帧降级

`assemble` 把配方里的每个块都交给同一个 `Kernel::responses_request_with`（`prompt.rs`）构造；正常与缺帧没有两条不同的后缀代码。宿主为每个 Feed 返回 `Sample` 或 `Sample::Missing(说明)`：

- 缺帧 Feed 在它原来的位置得到 `[host] feed N: no frame in the requested window`，**仅替换该图像块**；同轮其余块（文本、Timing、图像、信号负载、回执、工具菜单、SQL/程序输出）保持相同语义、来源、权限与次序。宿主随后把缺失 feed 的配置 id 记入 `Assembled.missing`，由 `llm::start` 发射 `frame.missing`。
- 只有当本轮没有任何其它观察（没有已准备的帧/音频、没有非空文本或信号负载）时，才以 `NoObservation` 失败，不发送请求，不编造内容。
- **输入时效 `input.blocks[*].max_age_ms`（帧及 Round118 非帧来源）**：在组装请求时对启用的 `image`/`video` 帧 Feed 生效，普通预卷/即时交付的帧与可信 staged 帧同样检查：任一帧 `captured_us > now` 或 `now - captured_us > max_age_ms*1000`，该帧 Feed 即按缺帧处理（文本块仍在时写 `[host] feed N: no frame in the requested window` 并发送其余内容；唯一观察过期则 `NoObservation`，不发请求）。一个 capture Feed 被多个启用的 `image`/`video` 块以 `feed:<id>` 引用时取其中最小的 `max_age_ms`（最严格者）；关闭的块不声明约束。
- **音频（`audio`）**：`PreparedSample::Audio` 没有逐 clip 时间戳；使用既有 `PreparedBlock.prepared_us`（`Host::stage_captured_audio` 把调用者传入的 `captured_us` 写在这里）作捕获/暂存年龄。只有启用的 `audio` 块声明 `max_age_ms` 时执行 `prepared_us > now`（future）或 `now - prepared_us > max_age*1000`（stale）拒绝；边界等号新鲜，缺省/0 的清单时间在声明上限下为过期。被拒音频变成 `Sample::Missing`（`no audio in the requested window (prepared_us is from the future or older than max_age_ms)`），不计 observation；其它观察仍在则只替换该块，音频是唯一观察则 `NoObservation` 无请求。**残余信任边界**：`prepared_us` 是可信嵌入者提供的 host monotonic 暂存/捕获时间，D6 式外部测量证明不在本切片，不将它升格为独立硬件捕获时间。无 `max_age_ms` 保持旧行为。
- 本轮新增音频只在实际进入模型请求时约束动作期限。路由不支持音频而保留的文字提示、因预算裁掉的片段都不占用期限。相同内容可来自不同采样时刻，保留片段沿用各自所属块的 `prepared_us` 与 `max_age_ms`。用 `cargo test --manifest-path kernel/Cargo.toml --locked --all-features --test w5_input -- audio_deadline_` 可复测两种路径。
- 已提交的音频随所选 `CachePoint` 进入下一轮。同一个 Host 按不可变消息及片段次序保留捕获时间和原期限，原位置仍为启用的音频块时还要取当前限制与原期限中较早者。放宽或删除配置不能延长旧片段的有效期。时间信息仅存于当前 Host，独立导入、复制或重新加载的消息即使波形相同也没有可验证的原时间。启用音频时效或轮次有效期约束时，来源不明或时间晚于当前时刻的历史片段不能为需要新鲜证据的动作提供依据。
- 若所选历史含音频而新路由只接收文本，Host 在发送前返回 `UnsupportedModality`，保留原历史。可切回支持音频的路由，或显式选择不带旧音频的上下文。运行 `cargo test --manifest-path kernel/Cargo.toml --locked --all-features --lib --test w5_input -- audio_history_ audio_deadline_` 可复测。
- **程序结果（`program`）**：只对正式 `Host::record_program_text`/`finish_program_text` 实际缓存结果（Ready/Empty/Failed，含 producer-stopped tombstone）的既有 `ProgramOutput.updated_us` 做年龄检查；它是宿主单调时钟在最近文本 chunk/终态更新时记录的时间，代表结果内容/状态最近更新，不等同程序开始计算时间、也不持久化。声明 `max_age_ms` 时 `updated_us > now` 或 `now - updated_us > max_age*1000` → `Sample::Missing` 并写 `[host] feed N: no program result within max_age_ms (result update time is stale or from the future); cached text is not sent`，不发送旧缓存文本也不计 observation；只有该块则 `NoObservation`。**静态定义/诊断不作年龄对象**：已安装但从未调用（`empty`）、`not-wired`、未授权/无读权限诊断没有结果时间证据也不含旧输出，不因 `max_age_ms` 被判过期；定义/程序注册表本身不是采样结果。已注册 producer stopped 等实际缓存终态仍按 updated_us 处理。
- **回执（`receipts`）**：每条 `tools::Receipt.at_us` 是内核既有行动回执时间。启用块有 `max_age_ms` 时仅渲染 `at_us <= now` 且 `now - at_us <= max_age*1000` 的回执；stale/future 条目一律不发送。混合时只发新鲜条目并附 `[host] feed N: omitted K receipt(s) outside max_age_ms`；实际存在回执但全部被过滤时返回 missing 诊断 `[host] feed N: no action receipt within max_age_ms (stale or from the future); no receipt is sent`，不计 observation，若它唯一则 `NoObservation`。原本就没有回执的静态空历史仍为空，不当作过期。无上限保持全部旧回执（旧行为）。
- **信号负载（`signal`）**：signal-sourced `program`/`receipts`/`sql` 块实际渲染的是触发该轮的 signal/call payload（prompt builder 直接注入，不当程序/SQL查询执行）。payload 自身没带原始创建时间，但 `Turn.fired_us` 是内核已有 host monotonic 轮次发射/交付时间；对每个启用的 signal-sourced 块声明 `max_age_ms` 时，`fired_us > now` 或 `now - fired_us > max_age*1000` 则整条 payload 被 guarded prompt builder 替换为 `[host] feed N: signal payload omitted (round delivery time is from the future or older than max_age_ms)`，不注入任何旧 payload 文本且不计 observation；只有它时 `NoObservation`。**残余**：年龄从轮次 fired_us 起算，不证明 payload 最初被创建的时间；若 payload 在入队/转发前已长期滞留，本切片不会追溯原始创建时间（无此字段，不伪造）。无上限/新鲜路径不变，静态定义或无 payload 不老化。
- **SQL 非 signal 查询（`sql`）**：不是缓存的历史采样，`archive.query`/`deferred_query` 在本轮组装时刻同步执行 `text_for`，并检查 writer watermark/上下文可见性；结果生成时间就是 `now`（age 0），没有更旧缓存结果时间戳可超龄。因此 `max_age_ms` 对 SQL 不拒绝、也不把静态 SQL 定义或查询结果误判过期；历史行内容是查询数据，不是过期的输入快照。未授权/未注册/not-wired 诊断保持静态。
- **静态块**：`text`、`timing`、`tools` 是配置/内核统计而非带捕获时间的样本，不参与 age 拒绝。未声明 `max_age_ms` 的所有旧路径行为不变。
- **最终动作前复查**：组装时的新鲜不是永久许可。`assemble` 记录本轮实际使用证据的最早时间戳 `evidence_us` 和最早硬到期 `evidence_deadline_us`（帧的 `captured_us` + `input.blocks[*].max_age_ms` 与 capture `latest.max_age_ms` 的严格者；音频 `prepared_us`、回执 `at_us`、程序 `updated_us` 同理）。内核在 `open_stream` 将该截止与 validity 截止取较早者作为动作硬门：`validity.max_age_ms` 的 anchor 为 `min(opportunity_us, evidence_us)`（无观测用 opportunity）；准入等待、装配、模型耗时、内核排队都消耗同一预算。动作在 `now >= deadline` 时置 `Stale`（零设备派发），`valid_job_at`/最终守卫/设备适配器 TTL 同源。`EffectQueued` 后终态仍为既有的 `EffectRejected`（原因 `stale before dispatch: the effect missed its freshness window`），并计入 `stale_actions`/`Kernel::stale_effects()`；不得用新帧替换旧帧，也不得用调度时钟刷新观测时间。持续对话中已提交进 history 前缀的图像同样是本轮实际使用的观测：宿主按图像 URL 保存其被首次使用时的原 `captured_us`/证据截止（同 URL 取最老/最严者），后续轮即使只从 history 读到旧图、没有新 suffix 图，也必须沿用该原始证据时间与 deadline；历史里没有可信时间来源的旧帧在声明了 validity 或帧龄上限时 fail-closed（deadline=0），不得当作新观测。此收紧无配置 opt-out。
- 输入块顺序完全按当前配置快照 `input.blocks` 排列，采集 Feed 与工具尾随其后；修改配置重排块后，下一轮按新顺序发送。降级路径不再单独排版，也不再丢弃 Timing。

### 时延块与预测口径

Timing 块只读本轮的配置快照与内核调度状态：周期源取 `runtime.base`（含抖动）的下一到期、周期、`limits.expires_at_us` 与 `limits.max_fires - fires`；一次性源已消费则为 0；条件、信号、外部源没有确定时钟。旧的非契约槽仍读 `slot.schedule`，行为不变。

统计只取 `Host::latency`（`TimelineStore`）中与供应商、模型、思考档位、协议及**本轮最终实际图片负载**（采集预算与后缀裁剪之后真正发出的图像）完全相同的桶；`host.window` 不再参与组装。组装从已准备图像得到初值；若预算裁剪把最终负载跨到另一个图片档位，则用最终档位的桶重建 Timing 块并重新估算，直到桶与发出图像一致（提交记录时 `llm::start` 用同一最终 `image_load` 建桶）。输出格式：

```
p50/p95 TTFT=a/bms TTFA=c/dms response=e/fms scope=[provider/model/effort=…/functions/image_tier=N]
```

- `response` 是发送到整轮结束的时间，旧版误标为 `RTT`。仅直接新建连接有独立测量时，`round.timeline` 才会附带 `direct_connect_us`、`assumed_handshake_rtts` 和 `net_rtt_estimate_us`。样本足够时 scope 中追加 `net_rtt_est=9000/12000us`，对应 p50/p95。连接复用、代理连接和没有测量的传输不会贡献新的握手样本。
- 估算取 ureq 默认连接器的耗时除以假设的往返次数（HTTP 一次，HTTPS 默认两次）。这包含连接建立、本机调度、TLS 校验或地址重试的成本，不能当作纯网络实测值。统计不发送探测请求，不借用模型生成时间，不为复用连接补零。
- 周期/一次性源在每个分位后追加 `~计划数/计划数 slots`（`Schedule::forecast` 按剩余次数与到期截断）；条件/信号/外部源写 `no fixed schedule`，不编造未来轮次。
- 桶不存在或样本不足 `min_samples` 时写 `p50/p95 no samples …`；同一供应商/模型/档位但协议不同也是冷桶；scope 中的 `image_tier` 是最终图片档位，跨档裁剪后显示裁剪后的档位。
- 配置了 `inference.target_ttfa_ms` 时，Timing 末尾追加本轮快照的 `target_ttfa=125ms`。同桶有足够的 TTFA 样本时才追加 `p95_overrun=175ms`，表示历史 P95 超出本轮目标的时长，向上取整到毫秒，达标为零。不配置 Timing 就不注入。目标是软调度声明，不取消合法动作、不改变思考档位/排队/权限，也不放宽 validity；超时只如实记 overrun。
- 已提交轮次的 `round.timeline` 事件保留旧 `target_ttfa_ms` / `ttfa_overrun_us`（后者仍是发送→首动作的 provider-stage 兼容字段）。契约机会口径另加 `opportunity_us`、`admission_wait_us`、`assemble_us`、`opportunity_ttfa_us = first_action_us - opportunity_us`、`opportunity_overrun_us`、`evidence_us`、`evidence_deadline_us`、`action_deadline_us`、`stale_actions`。没有有效首动作（只有 queued/stale/rejected）就没有 `opportunity_ttfa_us`/overrun，绝不计作达标。
- 某指标没有观测（例如从未发生动作）就不输出该字段，尤其不会把 TTFA 报成 0。

### 多供应商路由与能力协商

- `transport::ModelRouter` 按 `(provider, model)` 选择端点：每条 `ModelRoute` 带该端点的 `ProviderConfig`（端点、模型/effort 白名单、输出上限、工具策略）、声明的 `ModelCapabilities { text, image, video, audio }` 与对应 `ModelTransport`。`HostDeps.model` 可直接传入路由器；两个端点各收各的模型、effort、`max_output`、工具菜单与协议指令。
- 组装开始先调用传输的 `route_ok(provider, model)`；构造完 `ModelRequest` 再调用 `check_request(&request)`（`ModelRouter` 与 `HttpTransport` 复用 `build_body` 做 provider 一致性、模型/effort 白名单与输出上限校验）。任何一项不通过都以 `AssemblyError::RouteRejected` 在开流前失败：不发请求、不改走宿主默认账户或另一端点。
- `ModelTransport::capabilities` 未声明时沿用旧能力（`ModelCapabilities::legacy()`：文本/图像/预卷视频帧支持，音频拒绝）；`HttpTransport` 本身与脚本化测试替身不内置能力字段。正式配置文件可在 `model_routes[].capabilities` 为附加路由声明 `{text,image,video,audio}`（缺省 true/true/true/false；主模型路由固定用 legacy 能力）；`hr-host` 的 `prepare_models` 在这些路由进入 `ModelRouter` 时把声明传给 `ModelRoute.capabilities`。路由声明的能力**只约束媒体块**（图像/视频/音频）；文本形状 Feed（回执/SQL/程序输出/过滤文本）跳过该扫描并由顶部的文本能力统一检查，绝不会被改写成 omitted 或触发 reject。声明不检查供应商真实协议，详见“已知限制”。
  - 支持：帧与视频编码帧作为 `input_image` 发送，视频块前加一条 `[host] video block N: k pre-rolled frame(s)` 说明；音频片段作为 `{"type":"input_audio","audio_url":…}` 发送。
  - 不支持：默认在该块位置写 `[host] block N: <modality> is not supported by route provider/model; omitted` 并记入 `round.assembled.degraded`（`Degradation::UnsupportedModality`）。块配置 `params.on_unsupported = "reject"` 时直接以 `AssemblyError::UnsupportedModality` 在发请求前拒绝。若整轮没有任何可用观察（仅剩不支持的内容），同样以 `UnsupportedModality` 失败，绝不把缺失内容当成功。

### 要求当轮提供足够的媒体

需要画面和声音共同决策时，在启用的 `image`、`video` 或 `audio` 块上设置 `params.min_media_items`。例如，以下两个输入块要求来自采集源 11 的至少两帧画面，以及本轮第 1 号块的至少一段声音。采集源和音频生产者需另行配置。

```json
[
  {"kind":"video","source":"feed:11","params":{"min_media_items":2}},
  {"kind":"audio","source":"program:17.cue","max_age_ms":160,"params":{"min_media_items":1}}
]
```

该值为正的 32 位无符号整数。省略时保留原有降级行为。宿主在模型能力、有效期和预算处理后核对当轮实际保留的内容。重复引用一个采集源时，同一个帧槽只计一次。静止画面的两个独立采样仍算两帧。声音按块位置分别计数，每段音频计一项。历史、临时视图和缺失提示不能补足数量。

最终检查发现不足时，宿主发出 `FrameMissing`，记录 `block`（从零开始）、`feed`、`required`、`available` 和缺口 `count`，然后中止该轮。不会请求模型。整轮无观察、权限不足、明确拒绝不支持的模态等情况仍可能在更早的检查中结束。此选项只约束输入数量。需要限制采样年龄时同时设置有效期，需要识别静音或配对音画时由输入生产者或专用程序检查。

### 预算

采集源的 `capture.feeds[].detail` 随每张图像写入 Responses 的 `input_image.detail`，也保留在已提交的历史中。同一 URL 来自不同采集源时各自计费估算。采集预算、上下文估算与历史回放都使用该提示，旧历史缺少提示时按 high 保守估算。low 和 high 由供应商解释，宿主保留原始编码和坐标，不保证远端实际分辨率或计费。

发送前用 `budget::estimate` 估算（展开的检查点路径 + 本轮后缀 + 工具 + 输出预留）：

1. **采集预算**（`capture.budget.*` 与 `HostConfig.budget`）：图像张数、字节、视觉 token 超限时丢弃最旧且未固定的图像，原因写进 `round.assembled` 的 `degraded`。
2. **上下文窗口**：超限时调用 `budget::plan_compaction`。规划出的历史编辑需要授权（`Authorization::required` / `host_only`），**本轮不执行**——只把“需要授权的 N 步未执行”记进降级原因；宿主只降级自己的后缀：先丢最旧且未固定的图像，再按累积量丢最旧的块。仍然超出时以 `OverBudget` 失败并给出超出量与阻塞原因，绝不静默截断。

## 3. 三种协议

| 协议 | 解析器 | 进内核的入口 |
|---|---|---|
| Functions | `FunctionsParser` | `tool_chunk(stream, id, {"after":[...],"action":{...}}, end=true)` |
| Compact | `CompactParser` | `compact_delta(stream, "C x y;" / "S text;", now, resolve)` |
| Symbols | `SymbolsParser`（绑定来自配方的 `Offer::Symbol`） | `symbol_delta(stream, seq, "<code>", now)` |

- **Compact 与 Symbols 的写法回写。** 内核只在这两个协议上接受 `compact_delta` / `symbol_delta`。宿主解析器是意图的唯一来源（编号、`after`、资源、错误），封口后的意图按协议语法写回，由内核在自己的解码器里按配方的要约再授权一次。
- **推理增量永不进入解析器**：`ReasoningDelta` 与 `Other` 事件既不喂解析器也不算首 token。
- **首 token**：第一个携带模型输出的事件（文本增量、条目、工具参数）记 `Kernel::first_token` 与 `round.first_token`。
- **每条完整意图立即处理**：封口即处理，随后 `dispatch_effects`，不等流结束。
- **解析错误**：任何解析错误中止本轮（`abort_stream` + 失败收尾），已发生的动作不重放。
- **Compact 的 `A id` 与 Functions 的 `macro` / Ring 2 的 `run(op)`** 都落到宏路径，见第 4 节；显式 `execution: "macro_selector"` 的 Ring 2 Functions 选择器轮只下发 `run` 工具（`op` 为版本钉死的 `id@version` 枚举），由正式 `macro_host` 核对轮快照、允许清单与 live use grant 后经 `MacroRunner` 执行。selector 轮在 Host 意图分派入口另有不可绕过的白名单：只有 `run` 的 `Macro` 与协议自己的无 `call_id` 结束标记可进入分派，其他伪造工具（含 `edit`/`sql`、直接动作、tg/signal/view/trace/define 等）在进入各自处理器前统一以 `intent.refused` 加错误 `function_call_output` 拒绝，零设备/归档/宏效果；`intent.refused` 是正式可观察回执而非仅静默跳过。详见 `docs/MACROS.md` 第 11 节。

## 4. 意图到内核的映射

已提交的 Functions 历史为每次显式控制调用保留一条同 `call_id` 的 `function_call_output`。成功时 `text` 返回 `accepted`，`wait` 在前置工作终结并放行时返回 `settled`，`end` 返回 `ended`，`renew` 返回 `requested`。这些值位于输出 JSON 的 `status` 字段。`requested` 仅表示已提出请求，最终续订结果以轮次结束事件为准。被拒绝的调用返回错误。协议隐式结束、Compact 和 Symbols 的成功控制指令不新增工具回执。

| 意图 | 处理 |
|---|---|
| `Effect`（click / dblclick / fill / press / key_down / key_up / hold_key / hold_button / move / scroll / hover / focus / virtual_click / speak / display / announce / capture） | 翻译成内核动作线格式并 `tool_chunk`；`after` 映射到本轮已入队的调用编号，引用非效果意图的 `after` 视为已满足；被拒绝的前置意图使后继拒绝 |
| `Effect(any / track)` | **模型轮不能直接用 `program_any_click_dynamic` / `program_track_click`**（内核要求程序轮 Turn）。改为投给宿主绑定的工具 Trigger：`Host::bind_tool_handle("any" / "track", handle)`；句柄存在时用 `kernel.call` 投递负载（`any`：`{"task","count","selector"}`；`track`：`{"track"}`；有显式额外资源类时两者另带 `extra_resources`，由内置工具程序绑定到最终本地 click），程序轮执行后回复作为该调用的工具结果；句柄不存在时返回明确错误回执、不执行任何效果。工具 Trigger 只能被**调用**到达（带回复通道），信号不行 |
| `Manage` | `harness.tg(&mut turn, line, now)`（流中即时执行），回执作为该调用的工具结果；Ring 2 由 tg 暴露策略只接受 `+`；`new self` 仍等提交阶段 |
| `Signal` | 配方路由名 → `kernel.signal_with`（带 `harness.has(…, "signal")` 授权）；`Tn` 编号 → 同上；否则按信号名 `kernel.signal_named_with`；负载与认证发送者随信号进入轮次，`Signal` 输入块由内核放进提示；超限负载由内核拒绝并变成明确回执；子轮次由宿主接管 |
| `Call` | `kernel.call` 后宿主接管子轮次，将 `Reply::poll` 的返回值作为工具结果。若 `programs.call_timeout_ms` 为正，宿主从接收调用起计时，将回复期限纳入 `next_wake_us`。期限到达时仍未收到回复或调用被取消会产生错误回执。零值不给模型发起的调用另设回复期限 |
| `Reply` | `kernel.reply(&mut turn, value)`（流中即时执行） |
| `Edit` / `Sql` | 本基线没有接上下文归档，返回明确错误回执 |
| `Program` | 按名字或编号在 `ProgramRegistry` 里找修订，再找绑定该修订的实例并投递；找不到时错误回执 |
| `Macro` / `Define` / `Publish` | `intents::macro_intent` 转交 `host/macro_host.rs`：`define` 发布旧形状或完整 `MacroDef` 版本（Ring 1 可发布，Ring 2 被注册表拒绝），按宿主风险策略复核 `high_risk`，由发布者向目标 Trigger 授予版本钉死的 `use` 权限并给 Symbols 下环绑定字符；`macro` 调用宏注册表并在步骤完成/取消后把回执写回调用轮次。详见 `docs/MACROS.md` 第 11 节 |
| `Text` | 仅在 `output.free_text` 为真时进入本轮输出与分支。关闭时也会过滤 `response.output_item.done` 携带的完整 `message`，保留工具调用和回执配对。Compact 和 Symbols 的指令增量仍按协议处理 |
| `Wait` | 暂存后续意图，等此前的动作、子调用、宏和需取回本轮后处理的操作全部终结，再按原序放行。若还要求前置动作成功，需显式指定 `after` |
| `End` | 解析器停止接受新命令，本轮进入排空 |
| `Renew` | 请求续订来源 Trigger，结束本轮时由内核按权限、续订模式和剩余次数裁定 |
| `View` | 仅 Functions 的 `view` 核心工具：原始参数交给 `host::view::Host::view_intent`，按当前配置快照、`VIEW` 权限、路由图像能力、参数边界与纯观察上限校验。接受后为本 Trigger 的下一次实际模型轮预约临时观察；下一轮 recipe 用保留的 view feed 替换配置 capture feeds，缺帧/预算/能力不支持时显式失败，不静默回退；提交时剥离临时图与注解并保留短省略说明。详见 `docs/ACTIVE-VISION.md` |

**边界（硬）**：`output.actions`（动作白名单，接受适配器名与内核入口名）、`output.macros`、`output.lifecycle`（tg 行映射到 `fire/renew/pause/resume/stop/delete/copy/new`，非生命周期动词在白名单非空时被拒）、`output.max_actions`。越界意图不执行，返回简短错误回执，并发射 `intent.refused` 事件。

**直接动作回执**随 Functions 轮次提交。每个获准入队的直接动作按原 `call_id` 配对一条 `function_call_output`，`output` 是形如 `{"status":"applied"}` 的 JSON 字符串。回执只带状态，省略设备诊断和动作参数。

服务商用消息项的 `id` 传递参数时，宿主按已声明的 `call_id` 关联调用、事件和回执。完整调用项和参数完成事件可以先后到达，分支只保留一次调用，优先保留完整项。无法解析出非空调用编号或试图改绑已用编号时，宿主报告协议错误，不会发出新的动作。

- `applied` 表示设备确认执行或宿主已完成输出。已下发的动作若随后被撤权，仍保留真实回执。
- `uncertain` 表示结果无法确认。宿主不会重放该动作，也不会放行依赖其成功的动作。
- `rejected` 表示执行被拒绝或失败。内核还能给出 `denied`、`condition_failed`、`stale`、`skipped` 和 `cancelled`。入队前拒绝的调用沿用原错误回执。

**委托动作回执**由内置 `any`、`track` 工具 Trigger 返回。成功时保留各自的选择结果。已下发的单次动作若以设备拒绝或结果不确定结束，仍有权收取回复的调用方会得到 `status` 为 `rejected` 或 `uncertain` 的错误回执。两种结果都阻止依赖其成功的动作，设备诊断留在宿主。动作只计入子轮账本。下发前被守卫拦截或回复权限失效时不附带设备状态。普通程序返回的同形 JSON 仍按程序值处理。

**共享工具的输出范围**取触发时的配置，叠加当前权限和实际提供的入口。菜单、工具搜索和执行都按目标区分。特别是 `output.actions` 仅含 `type` 时，坐标填入也会被拒绝。原来依靠 `type` 填入坐标的配置应显式增加 `fill_at`，并在工具列表中提供该入口。

| `output.actions` 中的名称 | 模型可使用的形式 |
|---|---|
| `fill` | 所提供的全部填入形式 |
| `type` | 当前输入位置或对象编号 |
| `fill_at` | 仅坐标填入 |
| `scroll` | 所提供的全部滚动形式 |
| `scroll_at` | 仅坐标滚动 |

Functions 的 `key_down` 与 `hold_key` 共用内核入口，输出白名单仍按各自的工具名检查。绑定 `HoldKey` 的静态符号发出 `hold_key`，仅允许 `key_down` 时不显示该符号。

`any` 和 `track` 与直接设备动作共用调用轮的 `output.max_actions`。内核接受工具调用时扣一次，目标缺失或后续执行失败也不退还。未获授权或未能投递的请求不扣额度。实际点击只记在工具子轮的设备账本里。

**动作依赖**按本轮封口序号传递。前置动作还在等 `new self`、归档编辑或子调用回复时，依赖它的动作也会等待。同一流内的直接动作由内核调度。`any` 和 `track` 在子轮中执行，只有前置动作确认成功后才会投递。重新开流后仍须等待这些选择器的实际回复。前置动作失败或结果未知时，后继不会执行。

**依赖。** `after` 引用的序号分三类：

- 指向已入队的效果 → 映射成内核调用编号，由内核按位图排序；前置失败使后继 `Skipped`。
- 指向需要 Turn 的意图（tg、回复、信号、调用、程序、Any/Track）→ 该意图在流上即时执行，所以依赖它的效果要么立刻满足（tg、回复、信号），要么等被依赖的调用回复后入内核（调用、程序、Any/Track）；仍等提交阶段的 `new self` 排在提交阶段重放。被依赖的意图被拒或失败时，依赖它的效果跳过并发 `intent.refused`（`dependency N did not succeed`）。
- 指向文本、屏障、结束或续订 → 已满足。

引用未封口的序号（解析器不会产生）与被丢弃的依赖都有事件。

静态符号可绑定 `Drag` 和 `DragObject`。无法映射的静态动作（如 `ButtonUp`）在配置解析或注册时拒绝，不发模型请求。

**`wait` 的毫秒数。** 解析器校验 `1..3000` 毫秒后丢弃，意图不带时长；屏障按“前置效果全部终结”放行，不按时钟等待。工具 schema 仍要求 `ms`（解析器要求），语义以本节为准。

**显式 `resources` 的调度含义**：命令声明的类别中，只有不属于该 op 固有类别的那些（`extra = declared − required`）会成为闭集粗类租约，沿内核命令进入 `Tools` 仲裁。固有类别仍由动作自身的细粒度 claim 表示，未额外声明的动作（包括普通 `click` 与 `speak`）不被粗化。互斥规则：`hid` 与所有非 output/virtual 的动作 claim（含 key/button/pointer/click/drag/typing/focus）互斥；`virtual` 与任意窗口的 virtual claim 互斥；`voice`/`hud`/`view` 与对应位的 output claim 互斥；同类显式租约互斥，不同类互不影响。额外类与动作 claim 在 reserve 时作为同一份 reservation 原子取得，等待时不占租约；成功或失败回执、最终 guard 否决随 ticket 一起释放，`abandon_stream` 释放其流仍持有的 grant；撤销/取消/`after`/过期与重试沿用既有语义。`any`/`track` 的额外类随工具负载交给内置工具程序并绑定在最终本地 click；Compact/Symbols 没有显式 `resources` 语法。宏/program 的类型化租约不在阶段 1：宏的 `effects.resources` 仍是开放策略词表。`effect.queued.resources` 继续是合并后的 required ∪ declared；带额外类时另带 `extra_resources`。

**调度优先级（阶段 2）**：该轮配置快照的 `schedule.priority` 在 `open_round` 换算为内核仲裁序（数值大者先；默认 1 对应旧默认 rank 128，0→129，legacy 无配置仍 128）。`set_priority` 保留旧语义（数值小者更急，供输入叠层与 `Job.priority`）并同时作为仲裁序。reserve 在满足依赖、guard 路径、权限、时效与资源（claim + 显式额外类）可用性的候选中按“公平轮次优先、再 rank、再原 round/call 顺序”授予；等待不占租约、Running 不抢占、不同资源并行、`after` 未满足不越过。被严格更高优先级的冲突授予越过 4 次就绪等待者提升为公平轮次，按提升序 FIFO、不降级；撤销/取消/失败释放资源，被拒绝/取消或依赖未满足的等待者不计。priority 不绕过准入与资源租约；`schedule.priority` 的启动排序（ready/deliver）不变。

**Functions 直接拖动**需要 `input.tools.tail` 显式列出 `drag`，并具备 HID 权限。用 `from_x`、`from_y` 或者正整数 `id` 表示起点，`to_x`、`to_y` 表示落点。两种形式都占用指针和左键。只带一个端点的旧命令得到拒绝回执，依赖它的动作不能执行。旧前缀的单端点工具定义不会对外提供，需使用新前缀。静态符号可绑定完整的 `drag` 或 `drag_object` 内核动作，执行时仍检查权限。

## 5. 提交与结束

- 流结束且全部效果终结后：`close_stream` → `collect_stream`（写入时延窗口）→ 拿回 `Turn` → 执行排队的意图 → 等调用回复 → `commit_branch(&mut turn, [后缀, 输出项, 配对的工具结果])`。
- `context.follow` 为真时 `retarget_prompt` 到新检查点。
- 决策：`Renew`（本轮续订意图或 tg 的 `+`）或 `Silent`；`finish(turn, decision)` 由 `Host::finish_round` 交回内核，发射 `round.finished`。
- **供应商缓存命中只来自真实回执。** `ModelRound.usage` 只保存 `TransportEvent::Completed { usage }` 带来的供应端 `usage` 对象；`round.committed` 事件的 `cache_hit_tokens` / `cache_receipt` 仅从其中的 `input_tokens_details.cached_tokens`（或 `prompt_tokens_details.cached_tokens`、`prompt_cache_hit_tokens`、`cached_tokens`）取值。没有该字段就是 `null`，不因本地前缀相同而声称命中。稳定前缀本身是不可变 `CachePoint` 链：新后缀经 `commit_branch` 成为父节点的新增量，旧节点与共享前缀不被改写。
- `round.committed` 的 `input_tokens` 和 `output_tokens` 取自同次回执的 `usage`。对应字段缺失时分别读取 `prompt_tokens` 和 `completion_tokens`。只接受非负整数，缺失或无效时记为 `null`。装配时的估算值和缓存命中数都不用于补算。
- 生命周期（续订、静默后恰好一轮 Grace、Grace 再静默即结束、次数耗尽、到期、撤 FIRE）由内核决定，宿主只负责把决策交对。

## 6. 失败与取消

| 情况 | 处理 |
|---|---|
| 传输 `Failed` / 解析错误 / 流中断 | 取消传输令牌；**只撤回本轮**未开始的 act（`DeviceBridge::cancel_pending_for`）并释放本轮按住的键与按钮（`release_for`）；已应用的动作保留回执且**永不重放**；效果排空后：没有未下发票据时 `close_stream` + `collect_stream` 取回 Turn、执行已封口的管理类意图、再以失败收尾；有未下发票据时 `abort_stream` 使其失效，被丢弃的意图逐条发事件。发射 `round.aborted` |
| 传输 `Cancelled` / `llm::cancel_round` | 同上 |
| 宿主紧停 | `llm::cancel_all` 之外，设备桥走 `estop`：撤回**全部**未开始的 act、发 `estop`、全量释放 |
| 提交阶段失败 | Turn 以 `fail_round` 归还 |

另一轮的效果与按住的输入不受本轮中止影响（10 Hz 并发场景下，任一轮失败都不会作废其它轮尚未开始的效果）。

## 7. 时延与事件

`timing::RoundTimeline` 记录本轮的 `input_ready_us`、`sent_us`、`first_byte_us`、`first_token_us`、`first_intent_us`、`first_action_us` 与 `round_end_us`。`capture_start_us` / `capture_end_us` 取本轮所用采集块的就绪窗口。`connected_us`（传输层不报告新连接）与 `observed_us`（宿主不观测效果）保持未知。成功轮次写入 `TimelineStore`（按模型 / 供应端 / 思考档位 / 协议 / 图片负载分桶），中止轮次不写。

设备桥实际派发本轮首张票据时记录 `commit_start_us`，这张票据终结时记录 `receipt_us`。已应用或结果不确定时，同时记录 `commit_end_us`。明确拒绝时 `commit_end_us` 留空。后续票据即使先返回也不会替代首票。纯宿主输出或无票的 `effect.dispatched` / `effect.applied` 事件可以确定 `first_action_us`，不会填入设备时间。

事件（`docs/OBSERVABILITY.md` 第 2 节的字段名）：`round.assembled`（含降级原因）、`round.first_token`、`round.first_action`、`effect.queued`（含 `seq` 与 `resources`，带额外类时另有 `extra_resources`）、`round.committed`、`round.finished` / `round.aborted`、`frame.missing`、`intent.refused`、`round.cancelling`、`round.timeline`。

## 8. 已知限制

- 归还失败时内核那一侧的流记账不会立刻恢复（见第 1 节“归还失败”）；宿主已经明确结束轮次并报告原因。
- 缺帧时降级发送并说明（见第 2 节）；只有本轮没有任何可用观察时才失败。
- `Any` / `Track` 依赖宿主绑定工具 Trigger（`bind_tool_handle`）；T04 阶段 2 注册内置程序 `any_click`、`track_click` 并绑定信号型工具 Trigger。
- 宏路径已由 `host/macro_host.rs` 接入（W3）：显式模型子步骤不再在 `Host::step` / `macro_host::pump` 中同步等待；请求挂在 `MacroInvocation.pending_models`，每拍用 `Receiver::try_recv` 有界排空（每个待决模型流每拍最多 256 个事件；单宏单拍上界=该宏待决模型流数×256，多宏相加；仍按事件数有限且不等待）后 `runner.settle`。`max_wall_ms` 从调用开始时刻一次算出绝对 `deadline_us`，不因文本/空/推理增量重置；超时、传输失败/断开、取消、撤权、紧停、批准撤销都取消 transport 令牌、释放共享准入并忽略迟到事件。准入/RPM/usage 口径见 `docs/MACROS.md` 第 11 节（RPM 与 `charged` 共用账本；并发按模型轮计数、宏子请求不另占槽；准入重试不写 `admission.*` 事件）。`target.kind=macro` 的 Trigger 已支持直接调度同一个 `MacroRunner`（task-19；正式配置入口、版本/授权/批准/参数拒绝、事件与 lifecycle 见 `docs/MACROS.md` 第 12 节），不创建自己的模型轮次；程序步骤的数据范围由宿主在步骤前按有效范围核验，`Kernel::call` 本身不携带数据范围。
- **工具菜单（R1-a）**：正式 Host 启动启用已安装宏处理器的 `define`/`macro` 核心工具。按 Trigger 的 Ring、协议与当前授权过滤：Functions 的 Ring 0/1 可看到 `define`（其 description 内嵌最小合法 legacy / rich `macro`+`bind`+`grant` 示例）；Ring 2 不显示 `define`；`macro` 仅在持有可用 live `use` grant 时显示；Compact/Symbols 不发函数工具目录，也不带 `tool_choice: "none"` 的无用工具。详见 `docs/MACROS.md` 第 11 节与 `host/assembly.rs::core_tool_names_for`。
- 上下文编辑与 SQL 需要宿主接上 `history::Archive`（归档接线在宿主进程任务）。
- **多端点路由已接正式配置与 `hr-host`**：`HostConfig.model_routes` 是顶层数组，每项包含与 `model` 同形的脚本或 HTTP 端点 `model` 及可选 `capabilities`（见 `docs/CONFIG.md` 的多模型示例与字段表）；须保留主 `model`，且 `(provider, model)` 组合在主模型与附加路由间唯一。`HostConfig::resolve` 把每个附加路由的能力带入 `Resolved.model_routes`，并在启动前校验 Trigger 的 `inference.provider` / `inference.model` 必须命中完整注册组合及其 effort / 输出上限。`hr-host` 的 `prepare_models` 在存在附加路由时用主端点（legacy 能力）加各附加端点构建 `ModelRouter`，且每条路由的 `ProviderConfig.models` 只保留已注册的模型/effort 对，不会因供应端预设或自定义端点放宽到未注册组合；没有附加路由时仍直接构建单端点传输。`ModelRouter` 因此不再只经 `HostDeps.model` 注入。
- **多端点验证边界**：正式进程回归 `kernel/tests/host_process.rs::registered_model_routes_dispatch_to_independent_scripts_and_reject_unknown_pairs` 用配置启动 `hr-host`，让两个独立脚本端点分别收到各自 Trigger 的文本请求，并验证重复组合、未知模型配置被拒；`a_model_key_is_not_in_the_adapter_environment` 覆盖附加 HTTP 路由的密钥环境擦除。路由选择、模型/effort/输出限制与块级能力降级/拒绝由库层和宿主组装回归 `w5_input.rs::w5_3_two_routes_keep_model_effort_tools_budget_stats_and_reject_mismatch`、`w5_4_capabilities_accept_or_explain_each_media_modality` 覆盖。以上是宿主、脚本化或模拟传输的验证；**没有**真实供应商 HTTP 多端点联网实测，也没有供应商原生音频/视频协议实测（下两条仍是边界）。
- **音频请求形状是宿主对声明支持音频的模拟后端的最小约定**（`input_audio` + `audio_url`）；真实供应商的原生音频格式未验证，不在本轮声称支持。**音频生产边界（Phase48–49）**：新增 bounded `media::audio::AudioFileProducer`，实际读盘解码 PCM/extensible PCM/有限IEEE float32 WAVE并规范化为 PCM16 data URL，经 `Host::stage_captured_audio` 进入正式 `PreparedSample::Audio` staged 路径；仍是本地文件输入，不是麦克风/预卷/ASR/全双工。没有音频设备或实时节奏生产者；`ModelCapabilities.audio` 在路由 API 与正式 `model_routes[].capabilities.audio` 声明中均可用，但它只是能力协商声明，不代表供应商原生音频已经验证。
- **视频块按预卷帧作为图像发送**并附块说明；供应商原生视频输入格式未验证。
- **元素绑定的指针效果**：适配器协议没有命中测试消息，默认策略（最小授权）下 `click {"id":n}` 这类元素绑定效果会被安全引擎拒绝（S20–S23）。宿主进程必须二选一：(a) 在构造设备桥时装配 `HitTestHook`（由设备或宿主实测目标元素仍在预期位置）——钩子接线属于 T07；(b) 在 `HostConfig.security.policy` 里显式关闭 `Rule::TargetIdentity`、`Rule::HitTestMissing`、`Rule::HitTestFailed`、`Rule::UnidentifiedTarget` 并承担后果——纯坐标场景（画布游戏）按后者配置，测试用的 `open_policy()` 也是后者。
- 拖动的设备端仍可因源对象不可见、落点越界或场景变化而拒绝操作。开始后被中断的拖动按实际回执处理，不自动重试。
- 排空的时间上限要读宿主时钟（每个取到的事件一次，见第 1 节）；注入时钟冻结时它不起作用。
- 排空丢弃 `truncated_by` 与 `overflowed`（见第 1 节“没接的标志与后果”）；转发通道无界，队列因此没有内存上界。
- `host/mod.rs` 的改动（逐处）：`Host` 增加私有字段 `llm_rounds`、`latency`、`window`、`prepared`、`due`；新增 `prepared_mut`、`latency`、`llm_rounds`；`register` 在模型实例上绑定前缀；`dispatch_turn` 的 `Target::Llm` 分支改为 `llm::start`，并带上该轮的期限；新增私有 `adopt_turn`（转调 `dispatch_turn`）与 `deliver_prepared`；`drive` 在运行器与设备桥之前调用 `llm::pump`；`next_wake_us` 为能自己推进的模型轮给出下一个瞬间；`estop` 调用 `llm::cancel_all`。
- `host/device_bridge.rs` 的改动（Lead 授权，为修复“中止撤回其它轮次”）：`DeviceBridge` 增加 `held`（按轮次记录按住的键与按钮）；新增 `cancel_pending_for(stream)` 与 `release_for(round, now)`；`submit` 记录 `HoldKey` / `HoldButton` 并在 `KeyUp` / `ButtonUp` 时销账；`estop` 清空账本。`cancel_pending()` 与全量 `Release` 仍只由紧停使用。
- 当前公开仓库未单独维护 `INTEGRATION.md` 集成对照页；模型轮行为以本页与 `kernel/tests/` 中的回归为准。
- **主动观察控制面（G-17/G-20）**：`view` 仅作为 Functions 核心工具提供，`view.enabled=false` 或无 `VIEW` 权限时菜单不展示且处理层拒绝；Compact/Symbols 不发函数工具目录，所以本基线不能直接调用 `view`（Ring 2 可用 Functions 专用入口；未增加宏步骤动词）。它接受后只写本 Trigger 的宿主内存预约并服务既有调度器产生的下一次实际模型轮，不新建调度器、不修改来源配置；`range`/`latest` 走共享时间轴持续采样，`preroll` 走原预卷计划且要求当前有 `next_due_us`。G-20 默认一次即弃、有界 TTL/轮数、连续纯观察熔断与临时尾缀剥离见 `docs/ACTIVE-VISION.md`。

## 9. 模型可见时钟与 Grace/临期提示（P01/P02）

正式模型轮在 `assembly::assemble` 之后、`transport.stream_into` 之前由 `host::notices` 计算单行易失尾缀，并只追加到 `ModelRequest.input` 的最后一条用户消息内容（若末条不是用户消息则新加一条 user 消息）；不修改已生成的 `round.suffix`/`commit_suffix`，不触碰 CachePoint/history。每个实际发出的请求都带 `[HR_CLOCK] now_ms=floor(now_us/1000)`；真实 Grace 轮（`Turn::is_grace()`）另带唯一 `[SYS_GRACE]` 防误停文案；非 Grace 周期轮按来源有效配置/内核状态附 `[TG_AGING]`。装配阶段的 token 预算用同文本的临时 `SuffixPart::Notice` 占位并在物化提交后缀前移除，degrade_suffix 不会把它当真实 suffix block 而丢掉最后真实块。请求在 `start_at` 只构建/注入一次，所以重装配/Compaction 重试不会叠加重复提示。详见 `docs/HOST.md` §14。

### M3 提交后缀延迟物化（task-151）

`Assembled.commit_suffix`/`ModelRound.suffix` 自 perf-media-9d 起为 `Option<assembly::CommitSuffix>`：assembly 只捕获文本/注解与不可变 prepared block 的 `Arc` 快照，不在请求热路径深拷多 MB data URL。`llm::commit` 处 `round.suffix.take()` 后调用 `materialize()`，从仍存活的不可变快照 `clone` 出新 owned `Value` 放入 history delta（独立于 outgoing request/CachePoint/prepared store）。ephemeral view 图片永不进入 plan，短 omission note 位于非 ephemeral parts 之后，行为与旧 commit_suffix 相同；易失通知仍只在 outgoing request 尾部追加。若准备 store 在 round 开始后被替换，捕获的 Arc 保留该轮原图 URL/注解快照，不会串到新一轮；该快照在 commit/round drop 后释放。

**Phase12 共享不可变历史值（本地候选）：** `CachePoint.delta` 内部改为 `Vec<Arc<Value>>`（`items()` 仍只暴露 `&Value`，外部 `CachePoint::committed` / `commit_branch` 的 `Vec<Value>` API 不变，读回/SQL 序列化/持久化格式逐字节相同）。真正提交前，`llm::commit` 对仅由 prepared images + 短文本组成的 suffix 可使用 Host 私有的有界 `CommitSuffixCache`（最多保留2个已物化消息）：相同的仍存活 `PreparedBlock`（以 Weak 源身份验证）/image index/detail/note/文本再次出现时直接复用同一 `Arc<Value>`，不再复制约4.8MB的 image URL；首次/不同/混入 audio/literal 的 suffix 仍走原 `materialize()` 全新 owned 路径。共享值不可变、无 `&mut` 暴露，outgoing/request/prepared store不变；历史/前端可继续把 `items()` 当只读值使用。缓存最多额外保留2条历史消息并随 Host drop 释放，不是跨 Host/跨授权缓存；语义、权限、预算、ephemeral view omission、write/rewind/compaction逻辑与持久化均未改。
