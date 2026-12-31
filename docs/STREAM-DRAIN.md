# 模型流的有界 drain（T-DRAIN / P0-D）

本文说明 `kernel/src/stream_drain.rs`：一路模型流事件队列的有界取用。模块独立——不解析、不判定封口、不派发、不改宿主；接入 `host/llm.rs` 由宿主核心负责人完成，见第 5 节。

| 文件 | 内容 |
|---|---|
| `kernel/src/stream_drain.rs` | `StreamDrain`、`Source`、`Signal`、`Sealed`、`DrainLimits`、`Limit`、`DrainBatch`、`ChannelSource`、`event_bytes`、`testing` |
| `kernel/tests/stream_drain.rs` | 37 个用例：积压与封口、三个上限、取消 / 失败 / 关闭 / 溢出、顺序与公平 |
| `kernel/examples/bench_drain.rs` | 模块级微基准 |

## 1. 问题与目标

审计实测：模型已经输出完整动作、但前面还积压着推理文本时，宿主每次推进只从一轮流里取一个事件（`host/llm.rs` 的 `EVENTS_PER_STEP = 1`），逐个处理文本。积压 32 个片段时动作派发 P50 4.931 ms、P99 285 ms（高负载 1.33 s）。即使模型不再花时间思考，旧片段仍会阻塞已生成的动作。

目标：在一轮流的队列里尽量多取事件交给解析器，遇到第一条封口指令立即返回让宿主派发；不越过未封口参数、不丢消息、不跨流饿死、不等 `Completed`。

## 2. API

### 2.1 `Source`：宿主适配的队列

```rust
pub trait Source {
    fn try_recv(&mut self) -> Result<Option<TransportEvent>, Closed>;
    fn len(&self) -> usize;
    fn overflowed(&self) -> bool { false }
    fn is_empty(&self) -> bool { self.len() == 0 }
}
```

- `Ok(None)` 是队列空但仍开着；`Err(Closed)` 是生产者已走、不会再有事件。关闭的队列先把它还持有的事件交完，空了之后才报 `Closed`。
- `len()` 只用于报告（`backlog`、`has_more()`、`truncated_by`）。只允许偏高（生产者先计数后发送），不允许偏低：偏高只是让下一次调用发现队列已空，偏低会把没取的事件藏起来。
- `overflowed()`：队列因满而丢过事件。只报告，drain 不替宿主决定怎么办。
- `ChannelSource::new(rx, backlog)` / `with_overflow(rx, backlog, flag)`：对接 `mpsc::Receiver` 与生产者自己的积压计数；取到事件时把计数饱和减一，所以宿主读到的计数始终是“这一轮还没取的事件数”。`with_bounded_accounting(rx,backlog,overflow,queued_bytes)`（PHASE125普通LLM有界sink）还持生产端 `EventSink::new_bounded` 的原子queued payload bytes计数，取到事件时按 `event_payload_size` 释放；`StreamDrain` 已报告 `batch.overflowed`，宿主在closed时据此给固定typed upstream-overflow abort而不把partial响应当正常收流。`with_global_payload_budget(..., arc_budget)`再接入每Host共享的`Arc<HostAcceptedPayloadBudget>`账本（G-Integration-4；PHASE126 normal池与PHASE123 macro池同账本）：每取到event按`event_payload_size`调用`try_charge(PayloadPool::Normal, bytes)`（同一临界区先子池12MiB、后Host总门24MiB，成功同时计入pool+total，拒绝零提交），超限则不交付该event、标`budget_exceeded`、记录typed `budget_refusal{scope,limit_bytes}`并Err Closed；`DrainBatch.budget_exceeded`/`DrainBatch.budget_refusal`与Host固定typed global-budget abort及additive `payload_budget`回执对应。预留累积保存于source `budget_reserved`，由Host在成功completed/失败/cancel/abort/cleanup统一`take_budget_reserved`调用`release(PayloadPool::Normal, bytes)`同时同减pool与total（once）；与per-stream queued_bytes即时释放不同，accepted预算直到该stream结束才归还。

### 2.2 sink 与信号

```rust
pub enum Signal { Continue, Sealed(Sealed), Terminal, Failed, Aborted }

pub struct Sealed {
    pub event_seq: u64,          // 封口的那个事件在本流里的序号
    pub intent_seq: u64,         // 解析器给这次封口的第一条意图的编号
    pub intents: usize,          // 这次封口带出几条意图（至少 1）
    pub call_id: Option<String>, // 协议有调用号时才有
}
```

sink 的签名是 `FnMut(u64, TransportEvent) -> Signal`：drain 把每个事件按顺序恰好一次交给 sink，并附上它在本流里的序号（从 1 起、严格递增，正是 `Parser::feed(seq, &event)` 需要的序号）。宿主在 sink 里把事件交给现有解析器并处理封口的意图，然后返回信号；drain 不看事件内容。

### 2.3 上限

```rust
pub struct DrainLimits { pub max_events: usize, pub max_bytes: usize, pub max_time_us: u64 }
pub enum Limit { Events, Bytes, Time }
```

`DrainLimits::UNLIMITED` 三个上限都不生效；`DrainLimits::RECOMMENDED`（= `Default`）是 256 个事件、1 MiB 负载、2 ms。检查顺序固定：先事件数、再字节、再时间。

### 2.4 `DrainBatch`：一次调用的结果

| 字段 / 方法 | 含义 |
|---|---|
| `events` | 本批取了多少事件（都交给了 sink） |
| `bytes` | 这些事件的负载字节（`event_bytes` 的估算，见 3.5） |
| `sealed: Option<Sealed>` | 让本批立即返回的那条指令的标识 |
| `terminal` / `failed` / `aborted` | sink 报告的流终态 / 失败 / 中止 |
| `closed` | 源已关闭，不会再有事件 |
| `backlog` | 源里还剩多少事件 |
| `has_more()` | `backlog > 0`：还有事件可取 |
| `truncated_by: Option<Limit>` | 被哪个上限截断；只有还有事件可取时才填 |
| `truncated()` / `ended()` | 是否被上限截断 / 流是否已结束（终态、失败、中止或关闭） |
| `last_seq` | 本批最后一个事件的序号；空批为 0 |
| `elapsed_us` | 从传入的 `now` 到调用结束的微秒数 |

### 2.5 `StreamDrain`

| 方法 | 作用 |
|---|---|
| `StreamDrain::new(waker)` | 关闭时调用 `waker`；时间用自带的单调时钟 |
| `StreamDrain::with_clock(waker, clock)` | 时间用 `clock`（`FnMut() -> u64`，与 `now` 同一时基） |
| `drain(&mut self, source, sink, limits, now) -> DrainBatch` | 取事件，见第 3 节 |
| `seq()` / `is_closed()` / `now_us()` | 已交出的事件序号 / 是否已观察到关闭 / 读一次自己的时钟 |

`now_us()` 给使用自带时钟的调用方一个与 `now` 同基的读数。`event_bytes(&TransportEvent)` 是字节上限用的负载估算：字符串按字节数，JSON 值按字符串、键名、每个数字 8 字节、每个布尔 1 字节计，不分配内存；它不是线路字节数，只用来界定一批能带走多少工作量。

## 3. 语义

1. **顺序、恰好一次。** 事件按到达顺序交给 sink，每个恰好一次；序号跨批连续。drain 从不丢事件、从不重放。
2. **停止条件。** 满足其一即返回：
   - sink 返回 `Sealed`（立即返回，批里带上标识；同一事件封口的多条意图由宿主在 sink 里一次处理完）；
   - sink 返回 `Terminal` / `Failed` / `Aborted`；
   - 达到上限且队列里还有事件（`truncated_by` 记下是哪个上限）；
   - 队列空；
   - 源关闭（先交完剩余事件）。
3. **进度下限。** 只要队列里有事件，一次调用至少取一个：三个上限从第二个事件起才检查。所以上限为 0、`now` 过时或时钟已走完都不会让某一路流停摆。
4. **截断判定。** 上限在两个事件之间检查，批次可能因为最后一个事件略微超出字节或时间上限——多出来的那一个事件不会被丢。队列已空时 `truncated_by` 为 `None`：没有东西被截掉。
5. **不越过未封口参数。** drain 不交出任何“指令”，它只交事件；未封口的参数片段留在 sink 的解析器里，下一次调用接着喂。`sealed` 只在 sink 明确报告封口时才有值。
6. **关闭与唤醒。** drain 第一次观察到 `Err(Closed)` 时调用宿主给的 `waker` 恰好一次，并在批里置 `closed`。之后 `is_closed()` 为真：再调用取 0 个事件、不再唤醒。`Terminal` / `Failed` / `Aborted` 不唤醒——它们在同一步里由宿主处理。
7. **溢出。** `overflowed` 只是把 `Source::overflowed()` 抄进批里。
8. **单写者。** 一个 `StreamDrain` 属于一路流，由该流的写者使用，不需要锁。

## 4. 上限建议

| 上限 | 建议值 | 理由 |
|---|---|---|
| `max_events` | 256 | 审计场景是 32 个片段加一条动作；一轮最多 128 条命令（`MAX_INTENTS`）。256 让“128 片段 + 动作”一次取完，同时一轮流在一步里最多占 256 个事件 |
| `max_bytes` | 1 MiB | 单条命令上限 64 KiB（`MAX_INTENT_BYTES`）。1 MiB 约等于 16 条最大命令；纯推理与文本片段远小于此 |
| `max_time_us` | 2 ms | 一步里花在单路流上的时间有顶，远小于 10 Hz 的 100 ms 周期 |

- **上限是“何时停”，不是“丢什么”。** 达到上限只让这一批返回，剩下的留在队列里；因为进度下限，上限再紧也不会卡住一路流。
- **时间上限与时间注入（ARCHITECTURE I5）。** 宿主把 `now` 注入 `step`，`now` 必须与 drain 的时钟同一时基；调用点传 `round.drain.now_us()` 而不是步骤的 `now`，原因见 5.2 的陷阱。两种接法：
  - 实时：把宿主的时钟交给 `with_clock`（`Arc<dyn host::Clock>` 包一层）。每个取到的事件读一次单调时钟，不 sleep、不阻塞；实测 33 个事件的一批里约 1.5 µs（见第 6 节）。
  - 冻结：给一个恒返回 `now` 的时钟。时间上限不起作用，由事件数与字节数两个上限负责有界；不破坏“步骤内不读系统时钟”的约定。
- **调参信号。** `truncated_by` 出现 `Events` / `Bytes` 说明上限偏紧（动作被推迟到下一步），出现 `Time` 说明解析本身慢；宿主可以按批统计。

## 5. 接入指南（`host/llm.rs`）

以下按统一宿主快照（`task/host` 的 `9830e81`）的现状写，接入时以当时的代码为准。

### 5.1 字段与构造

`ModelRound` 增加两个字段：`drain: StreamDrain` 与 `source: ChannelSource`（包住现有的 `rx` 与 `backlog`）；`EVENTS_PER_STEP` 及其循环删掉。`start()` 里：

```rust
let (rx, backlog, closed) =
    forward_events(transport.stream(request, cancel.clone()), host.stop_handle());
let stop = host.stop_handle();
let drain = StreamDrain::with_clock(move || stop.wake(), clock_reader(host.clock.clone()));
let source = ChannelSource::new(rx, backlog.clone());
```

转发线程、积压计数与 `closed` 标志都不用改。

### 5.2 `pump_round` 的 Streaming 分支

```rust
ModelState::Streaming => {
    // 时间上限从调用时刻起算：取 drain 自己的读数，不是步骤的 `now`（见下）。
    let started = round.drain.now_us();
    let batch = round.drain.drain(
        &mut round.source,
        |seq, event| handle_event(host, &mut round, seq, event, now), // 借用拆分见 5.6
        DrainLimits::default(),
        started,
    );
    if batch.closed && round.state == ModelState::Streaming {
        abort(host, &mut round, "the transport closed without a terminal event", now);
    }
    release_barriers(host, &mut round, now);
    poll_calls(host, &mut round, now);
    release_after_calls(host, &mut round, now);
    host.dispatch_effects(now);      // 封口的动作在这一步就派发
    sync_timeline(host, &mut round, now);
}
```

**陷阱：不要把步骤的 `now` 传给 `drain`。** 时间上限从传入的 `now` 起算，而 `Host::run` 在每一步之前读一次时钟，把同一个 `now` 传给整个 `step`；`llm::pump` 之前还有设备轮询、调度、预卷和前几轮的工作。负载高时 2 ms 预算在调用开始前就已经用完，于是每次调用只取 1 个事件（进度下限），drain 的收益静默消失：没有报错，只是 `events` 恒为 1、`truncated_by` 恒为 `Time`。所以调用点传 `round.drain.now_us()`——drain 自己在调用时刻的读数，让时间上限只量这一批本身。实时时钟下它是宿主时钟的当前值；冻结时钟下它恒等于步骤的 `now`，同一种写法两种接法都成立。用例 `a_stale_now_still_takes_one_event` 复现了这个现象。`now_us()` 要单独成句放在调用之前（它与 `drain` 都要可变借用 `round.drain`）。

### 5.3 sink 里做什么

现有 `handle_event` 原样保留，只是把序号换成 drain 给的 `seq`（不再 `round.seq += 1`；若别处还要这个字段，赋成 `seq` 即可），并把结果映射成信号。

`llm.rs` 自己已有 `Sealed` 枚举（一条封口意图的归宿），与 `stream_drain::Sealed`（封口指令的标识）同名，导入时取别名：

```rust
use crate::stream_drain::{DrainLimits, Sealed as DrainSealed, Signal, StreamDrain};
```

下文的 `DrainSealed` 都指 `stream_drain::Sealed`；`llm.rs` 的 `Sealed` 保持原样。

| `handle_event` 的分支 | 返回 |
|---|---|
| `TransportEvent::Cancelled` → `abort` | `Signal::Aborted` |
| `TransportEvent::Failed` → `abort` | `Signal::Failed` |
| `parser.feed` 报错 → `abort`（报错前已封口的意图照常处理） | `Signal::Failed` |
| `round.ended` 或 `Completed` → `parser.finish()` → `Draining` | `Signal::Terminal`（`finish` 失败 → `Failed`） |
| `step.intents()` 非空（已逐条处理） | `Signal::Sealed(DrainSealed::new(seq, first.seq).with_intents(n))`，有调用号时 `with_call_id` |
| 其它（推理、文本、条目、参数片段） | `Signal::Continue` |

`abort` 之后不要再把后续事件交给 sink：drain 收到非 `Continue` 信号立即返回，队列里剩下的事件留在原处。

### 5.4 `can_advance`、积压与关闭唤醒怎么保持

- `can_advance` 的 `Streaming => backlog > 0 || closed` 不用改。`ChannelSource` 减的是转发线程加的同一个 `Arc<AtomicUsize>`（先计数后发送），所以它仍然是“还没取的事件数”。一批在封口处返回且 `has_more()` 时，`can_advance` 为真，`next_wake_us` 给出 `now + 1`，下一步立刻接着取，不睡。
- 转发线程在通道关闭时置 `closed` 并唤醒，行为不变；这一步不能省——流在队列为空时结束，要靠它让宿主再走一步。
- drain 另加一次显式唤醒：它第一次观察到关闭时调用 `waker`（即 `StopHandle::wake()`）。`StopHandle` 的唤醒是代号加一，重复唤醒无害；即使以后去掉转发线程，关闭的流也一定会被叫醒并结算。
- `pump_round` 里 `batch.closed` 且仍在 `Streaming` 时按现有原因 `abort`，与今天的 `TryRecvError::Disconnected` 分支等价。

### 5.5 多轮公平怎么保证

- `llm::pump` 使用 `RoundId` 定位轮次。每次先读取传输已有的积压和关闭标志，检查撤权、取消及依赖。只等传输且没有新消息的轮次可跳过解析和设备检查。总线序号没有推进时也跳过时间线读取。若出现新动作事件，空闲流和未轮到的流仍会更新观测。队列发出消息、溢出或最后一个发送端关闭都会唤醒宿主。接收检查之后才到达的消息由唤醒代号和下次期限兜底。
- 默认每次泵送处理全部就绪轮次，每条流至多执行一次有界 drain。积压 400 个片段的一路流不会把另一路已封口的动作挤到下一步（用例 `two_streams_alternate_and_neither_starves`）。
- 嵌入式宿主可用 `Host::set_model_batch_limit(Some(limit))` 限制一次泵送中只等待传输的普通就绪流数量。先推进等待最久的流，同一批按轮次号排序。余下积压或关闭标志会让 `next_wake_us` 提供下一微秒。语音、撤权、取消、动作与调用回执、依赖和提交不占这个额度。它只控制这类流的分批，不能限制整步墙钟时间。传入 `None` 恢复默认行为。
- `host.dispatch_effects(now)` 留在推进动作的 `pump_round` 内。轮次 B 封口的动作仍在封口的那一步交给设备，宏的待决效果继续遵守原有顺序。
- 如果以后让一轮在一步里取多批，必须在各轮之间轮转，不能把一轮取空再取下一轮。

### 5.6 借用拆分

`round.drain.drain(&mut round.source, |…| handle_event(host, &mut round, …), …)` 通不过借用检查：闭包借了整个 `round`，而 drain 与 source 已被可变借用。两种做法：

- 把 `handle_event` 改成只接收它要改的字段（`parser`、`text`、`output`、`calls`、`sealed`、`held`、`deferred`、`after_deferred`、`pending_calls`、`timeline`、`ended`、`state`、`first_token`、`aborted` 等）；
- 或在 `pump_round` 里把这些字段解构出来、在闭包里直接用，闭包只捕获这些字段。

第二种形状已由用例 `a_sink_may_borrow_the_sibling_fields_of_its_round` 验证能编译。

### 5.7 接入后要测

在同一提交、同一输入上对比接入前后的 M4（完整函数参数事件 → `Device::send`，前面有 32 片段），并单独测预卷改动与本改动的交互，避免把两处收益算两遍；记录 `truncated_by` 的出现次数。

### 5.8 如何判断流式文本是否完整

普通模型轮把文本片段写进历史时，每轮共享 65,536 字节。Host 只保留能完整编码为 UTF-8 的最长前缀。若下一字放不下，后续片段即使更短也不会补进空位。工具调用可以分隔消息，仍共用这一轮的文本额度。工具参数的解析、调用回执和提供方单独交付的完整 `ItemDone` 保持各自的处理路径。后来的文本片段不会改写已完成的消息。

当分支提交了非空的流式文本，`round.committed` 的 `stream_text` 给出收到的字节数 `original_bytes`、保留的字节数 `retained_bytes` 和布尔值 `truncated`。例如已保留 65,535 字节后收到“好!”这四个字节，三个字段分别为 65,539、65,535 和 `true`。依赖完整文本的调用方遇到截断应丢弃这份候选结果。没有这组字段时不能据此推断上游是否完整返回。Functions 关闭自由文本时，丢弃的自由文本不进入这组统计。

允许的 `text` 工具在封口时按流顺序写入本轮暂存文本。遇到 `wait` 时，后续片段不能抢占它的位置。工具回执仍须等屏障解除，轮中止时不提交暂存历史。直接构造 `ModelRound` 的调用方需将 `stream_text` 初始化为 `Default::default()`。

这里的计数范围只包括 Host 用片段合成的文本。上游队列、单个传输事件和提供方完整消息的大小需要分别看待。回归见 `kernel/tests/host_llm.rs`，用下一次实际请求检查分块、工具边界和已完成消息。

## 6. 测试与微基准

```text
cargo test  --offline --all-features --test stream_drain
cargo run   --offline --release --all-features --example bench_drain
```

用例覆盖（均用解析期望断言：批内容、事件计数、标志、唤醒次数）：

| 情形 | 用例 |
|---|---|
| 0 / 1 / 8 / 32 / 128 个推理片段后紧接一条动作，第一批即封口 | `an_action_behind_reasoning_fragments_is_sealed_in_the_first_batch` |
| 今天的一事件一调用作对照（33 次调用） | `one_event_per_call_is_what_the_host_does_today` |
| 推理与可合并文本同一批 | `reasoning_and_mergeable_text_travel_in_the_same_batch` |
| 一个片段里多条动作 | `several_actions_in_one_fragment_are_all_sealed_by_that_event` |
| 部分 JSON：不派发、留在解析器、下一次继续（Functions 与 Compact） | `partial_arguments_stay_in_the_parser_and_the_next_call_continues`、`a_compact_command_is_sealed_only_by_its_semicolon`、`a_call_that_never_seals_ends_with_the_stream` |
| 取消 / 传输失败 / 解析错误 | `a_cancelled_stream_stops_the_batch_and_reports_the_abort`、`a_host_that_aborts_from_inside_the_sink_stops_the_batch`、`a_failed_event_stops_the_batch`、`a_parser_error_stops_the_batch_and_is_kept` |
| 断流、流关闭、终态后关闭 | `a_broken_stream_closes_the_batch_and_wakes_once`、`a_closed_queue_yields_what_it_holds_and_reports_the_close`、`a_bound_before_a_close_reports_the_bound_first`、`a_terminal_event_ends_the_batch_and_the_close_is_seen_next` |
| 队列溢出 | `an_overflowing_queue_is_reported` |
| 事件数 / 字节 / 时间三个上限各自截断并报告原因；无穷不截断 | `the_event_bound_truncates_and_reports_itself`、`the_byte_bound_truncates_and_reports_itself`、`the_time_bound_truncates_and_reports_itself`、`unlimited_bounds_never_truncate` 等 |
| 顺序、恰好一次、序号连续 | `every_event_reaches_the_sink_once_and_in_order` |
| 多路流交错、互不饿死 | `two_streams_alternate_and_neither_starves` |
| 转发线程形状的通道源 | `a_channel_source_takes_what_a_forwarding_thread_queued` |

微基准（`bench_drain`）：每个样本是一次 `drain` 调用，队列里已放好 N 个推理片段加一条封口的 click，计时从调用开始到返回封口动作；sink 是真实的 Functions 解析器。造队列、建解析器、结果断言都在计时之外。

本次运行（2026-12-18，Release，`--all-features`；机器：Qualcomm Snapdragon X Elite X1E78100，12 逻辑处理器，aarch64-windows；测量时其它任务在同一台机器上并行构建）：

| 场景 | 样本数 | 事件数 | split | P50 µs | P95 µs | P99 µs | max µs |
|---|---:|---:|---:|---:|---:|---:|---:|
| `drain/backlog-0` | 20000 | 1 | 0 | 1.000 | 1.200 | 1.600 | 9911.700 |
| `drain/backlog-1` | 20000 | 2 | 0 | 1.100 | 1.200 | 1.400 | 18661.800 |
| `drain/backlog-8` | 20000 | 9 | 5 | 1.700 | 2.200 | 2.700 | 7025.500 |
| `drain/backlog-32` | 20000 | 33 | 22 | 3.900 | 4.800 | 19.100 | 6404.400 |
| `drain/backlog-128` | 20000 | 129 | 72 | 12.300 | 15.700 | 88.400 | 6384.400 |
| `drain/backlog-32/frozen-clock` | 20000 | 33 | 0 | 2.400 | 2.600 | 3.000 | 6398.400 |
| `one-event-per-call/backlog-32` | 20000 | 33 | 0 | 5.200 | 6.200 | 16.300 | 9573.800 |

- **检查线。** 32 片段场景 P50 = 3.900 µs（0.0039 ms）< 0.5 ms，达到。
- **`split`。** 需要多于一次调用才取到封口动作的样本数。机器被其它构建占用时，单次停顿超过 2 ms 会让时间上限截断一批，随后一次调用补完；20000 个样本里 32 片段场景有 22 个。
- **负载。** 同一份代码在负载较轻的一次运行里：32 片段 P50 4.300 / P95 4.900 / P99 5.300 µs，`split` 为 0。两次运行的 P50 相差不到 1 µs，长尾随负载变化。
- **`one-event-per-call`。** 33 次调用的耗时之和，只含模块自身开销；宿主每步的开销不在其中，所以它与单次调用的差距远小于审计里 0.271 ms → 4.931 ms 的整机差距。
- **时钟。** 实时时钟比冻结时钟多约 1.5 µs / 33 个事件，即每个事件约 45 ns 的时钟读取。

## 7. 已知限制与未做

- **没有接入宿主。** 按任务范围，`kernel/src/host/**` 未改；第 5 节是接入指南，不是已验证的接线。
- **微基准是模块级。** 不含宿主每步的开销、内核入队与效果派发，也不含真实模型流；它说明 drain 本身与解析的耗时，不是 TTFA。
- **字节数是估算**（见 2.5），不是线路字节。
- **`backlog` / `has_more()` / `truncated_by` 依赖 `Source::len()` 的准确性**：允许偏高，不允许偏低。
- **溢出只报告**：丢过事件的流怎么收尾由宿主决定。
- **时间上限要读时钟**：每个取到的事件一次；与 I5 的取舍见第 4 节。
- **每路流一个 `StreamDrain`**，不能跨流复用（序号与关闭状态是流内状态）。
