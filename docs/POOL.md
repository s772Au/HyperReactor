# 常驻工作线程池（T-POOL）

`kernel/src/pool.rs` 是一个独立模块：两条道、短任务与长任务分开、线程数有上限、取消与紧停在零空闲线程时仍然有效、预热后不再创建线程。它不依赖新的 crate，不改 `kernel/src/host/**`，不改程序语义。

本文说明 API、语义、取消与紧停、接入指南与实测数字。测试在 `kernel/tests/pool.rs`，基准在 `kernel/examples/bench_pool.rs`。

## 1. 两条道

| 道 | 线程 | 等待 | 满时 |
|---|---|---|---|
| 短道 `submit_short` | `short_workers` 条常驻 worker，`Pool::new` 一次建好，之后不再创建 | 有界队列 `short_queue` | 拒绝：`SubmitError::PoolFull { lane: Short, workers, queued }` |
| 长道 `spawn_long` | 需要时才创建，上限 `long_workers`，建好即常驻；每条线程在任务运行期间只服务一个任务 | 不排队 | 拒绝：`SubmitError::PoolFull { lane: Long, workers, queued: 0 }` |

分道的理由：程序体会在 `ProgramCtx::wait_for` 上阻塞等宿主回复，转发线程整条流期间阻塞。它们占住线程的时间不可控，不能和短回调共用线程，否则一个长任务就能把短回调饿死（测试 `a_long_task_holding_its_thread_does_not_starve_short_callbacks`）。

线程名：`hr-pool-short-{i}`、`hr-pool-long-{i}`。

## 2. API

```rust
pub struct PoolConfig {
    pub short_workers: usize,   // >= 1
    pub short_queue: usize,     // 短道等待上限
    pub long_workers: usize,    // 长道线程上限，0 表示关闭长道
    pub shutdown_grace: Duration,
}

impl Pool {
    pub fn new(config: PoolConfig) -> Result<Self, PoolError>;
    pub fn config(&self) -> PoolConfig;
    pub fn id(&self) -> u64;                                           // 池身份，克隆共享

    pub fn submit_short<F, R>(&self, task: F, cancel: CancelToken) -> Result<Ticket, SubmitError>
    where F: FnOnce(CancelToken) -> R + Send + 'static, R: Send + 'static;

    pub fn spawn_long<F, R>(&self, task: F, cancel: CancelToken) -> Result<Ticket, SubmitError>
    where F: FnOnce(CancelToken) -> R + Send + 'static, R: Send + 'static;

    pub fn poll(&self, ticket: Ticket) -> Result<Option<Outcome>, TicketError>;   // 非阻塞
    pub fn wait(&self, ticket: Ticket, timeout: Duration) -> Result<Option<Outcome>, TicketError>;  // 阻塞
    pub fn cancel(&self, ticket: Ticket) -> Result<CancelOutcome, TicketError>;
    pub fn cancel_all(&self) -> usize;                              // 紧停路径，池继续可用
    pub fn forget(&self, ticket: Ticket) -> Result<bool, TicketError>;  // 释放已结束的票
    pub fn metrics(&self) -> Metrics;
    pub fn is_shut_down(&self) -> bool;
    pub fn shutdown(&self) -> ShutdownReport;
    pub fn shutdown_with(&self, grace: Duration) -> ShutdownReport;
}
```

`Pool` 可以克隆（共享 worker、队列与指标），`Send + Sync`。任务体收到一个 `CancelToken`，返回任意 `R`；结果通过 `poll` 取回（`Outcome::into_value::<R>()`）。

`SubmitError` 的四个拒绝原因：`PoolFull { lane, workers, queued }`（道满，带道名与现状）、`Cancelled`（提交时令牌已取消）、`ShutDown`（池已停）、`Spawn(String)`（长道线程创建失败）。都是显式拒绝：被拒的任务不入队、不创建线程。

`Ticket` 带池身份（`Ticket::pool_id()`），只在自己池上有效。**跨池使用票返回 `Err(TicketError::Foreign)`，不 panic**：池不读、不取消、不遗忘别的池的任务。四个票操作（`poll` / `wait` / `cancel` / `forget`）都先做这个检查。

`CancelOutcome`：`Queued`（已从队列取出，永不执行）、`Running`（令牌已置位，任务自行退出；同一任务再取消仍返回 `Running`）、`Finished`（已结束）、`Unknown`（本池不认识这张票：从未发行，或已被取走）。

`Outcome`：`Queued` / `Running` / `Finished { value, cancelled }` / `Cancelled`（排队中被取消，从未执行）/ `Panicked(String)`。终态结果只给一次：取走后票退休，之后 `poll` 返回 `Ok(None)`。

## 3. 语义

**顺序。** 每条道按提交顺序取任务。池不重排、不丢弃、不合并、不替调用方串行化。

**取消。**

- 提交时传入的令牌是父令牌；每个票在它之上再套一个子令牌。`Pool::cancel(ticket)` 只置子令牌，不影响同批其它任务；调用方取消父令牌则取消它提交的全部任务。
- 排队中的任务：取消后从队列里取出，**永不执行**，结果为 `Outcome::Cancelled`。
- 执行中的任务：令牌置位，任务自己轮询 `CancelToken::cancelled()` 退出，结果为 `Outcome::Finished { cancelled: true, .. }`。池不能打断一个不轮询的任务。
- 取消数按**任务**计，不按调用次数计：同一张执行中的票被反复取消，`cancelled_running` 只加一；`cancel_all()` 对已取消的任务也不再计数（测试 `cancelling_one_running_task_several_times_counts_it_once`）。
- 取消不需要空闲线程：`cancel` 只在互斥量内改状态，零空闲线程时同样有效（测试 `a_pool_without_an_idle_thread_still_cancels_and_reclaims`）。
- `cancel_all()` 一次取消全部排队中与执行中的任务，返回**本次**新取消的任务数，池继续可用。

**票与池身份。** 每个池有自己的编号（`Pool::id()`，克隆共享），每张票记着发行它的池。`poll` / `wait` / `cancel` / `forget` 先比对编号，不匹配就返回 `Err(TicketError::Foreign)`，不做任何事——跨池的票因此取消不了别的池的任务（测试 `a_ticket_of_another_pool_is_refused_and_changes_nothing`）。这是接线错误，不是运行时状况，所以用返回值而不是 panic：宿主循环不该因为一张错票而崩。

**紧停与 shutdown。** `shutdown()` / `shutdown_with(grace)`：

1. 置停止标志，此后提交一律 `SubmitError::ShutDown`；
2. 取消全部排队任务（不再执行），给全部执行中任务置令牌；
3. 有界等待 worker 退出并 join。超过 `grace` 仍在任务里的线程被 detach，计入 `ShutdownReport.threads_left`——线程无法从外部杀死，只能等任务自己返回（测试 `shutdown_waits_a_bounded_time_for_a_task_that_ignores_its_token`）。

**`shutdown` 不清空票表。** 停池之后仍可以用 `poll` 取回已结束任务的结果，这是宿主收尾时需要的。票表随 `poll` / `forget` 逐张释放，最后一个 `Pool` 克隆被 drop 时整体释放。

`Pool` 最后一个克隆被 drop 时做同样的事（有界）。因此紧停路径 = `cancel_all()`（保留池）+ 宿主退出时 `shutdown()`。

**令牌桥接。** `CancelToken::from_source(闭包)` 让池令牌观察外部状态。宿主的轮次令牌是 `programs::Cancellation`，接入时：

```rust
let token = pool::CancelToken::from_source({
    let round = cancel.clone();          // programs::Cancellation
    move || round.cancelled()
});
```

注意名字冲突：`transport::CancelToken` 已经存在（带 `is_cancelled()`），池的令牌是 `pool::CancelToken`（带 `cancelled()`），宿主代码里需要别名。

**任务 panic。** 被捕获，结果为 `Outcome::Panicked`，worker 继续取下一个任务。

**指标**（`metrics()`）：创建线程数（总数 / 短 / 长 / 已退出）、排队深度（当前 / 高水位 / 分道）、空闲线程数（分道）、排队等待与执行时间（合计 / 最大）、提交 / 开始 / 结束数、取消数（排队中 / 执行中）、拒绝数（满 / 已停 / 已取消 / 创建失败）、panic 数。

## 4. 保持 Ordered / Latest / 并发 / 独占

池不懂这些语义，由调用方在提交前决定。四个用法示例在 `kernel/tests/pool.rs` 里可运行：

| 语义 | 调用方做法 | 测试 |
|---|---|---|
| Ordered（同一来源串行，来源之间可并行） | 每个来源一个队列；该来源上一张票结束后才提交下一张 | `usage_ordered_keeps_each_source_serial_and_lets_sources_overlap` |
| Latest（后到覆盖排队中的同一键） | 记下该键排队中的票，提交新任务前 `cancel(旧票)` | `usage_latest_supersedes_the_ticket_that_is_still_queued` |
| 并发 | 一次全部提交 | `usage_parallel_runs_every_submission_at_once` |
| 独占（同一目标不重叠） | 目标级单闸门：运行中的实例结束后才提交下一个 | `usage_exclusive_never_overlaps_two_instances` |

Ordered 的骨架：

```rust
struct Source {
    queue: VecDeque<Task>,
    running: Option<Ticket>,
}

impl Source {
    fn pump(&mut self, pool: &Pool) {
        if self.running.is_none()
            && let Some(task) = self.queue.pop_front()
        {
            self.running = Some(pool.submit_short(task, token.clone()).expect("submit"));
        }
    }

    /// 每步调用：票结束后才放行下一个。
    fn poll(&mut self, pool: &Pool) {
        if let Some(ticket) = self.running {
            match pool.poll(ticket) {
                // 还在排队或执行：继续等。
                Ok(Some(outcome)) if matches!(outcome.state(), State::Queued | State::Running) => {}
                // 终态（Finished / Cancelled / Panicked）或票已退休：放行下一个。
                Ok(_) => self.running = None,
                // 票来自别的池：接线错误。
                Err(error) => unreachable!("{error}"),
            }
        }
        self.pump(pool);
    }
}
```

**宿主接入不需要重新实现这些语义。** 内核的 `enqueue_program` / `next_program`（`kernel/src/programs.rs`）已经执行入口的 `Access`（`Exclusive` / `Concurrent(n)`）、队列策略（`latest` / `ordered` / `parallel`）与在途上限；运行器出队之后才把调用交给线程。池只替换"出队之后起线程"这一步，不改变内核的排队规则。上表是给没有内核队列的调用方（转发线程、未来的独立生产者）用的。

## 5. 接入指南

### 5.1 `host/program.rs` 的 `Body::Thread`（现约 843–907 行）

现状：`std::thread::Builder::new().name("hr-program-{program}-{function}").spawn(...)`；`Running.thread: Option<JoinHandle<()>>`；`advance()` 在程序返回且效果排空后 `thread.join()`；`cancel_all()` 发 `ProgramResponse::Cancelled`；`shutdown()` 逐个 join。

改法（保持程序语义不变）：

1. `InProcRunner` 增加一个 `pool: Pool`（在 `new` 里建，或由 `HostDeps` 注入以便测试）。
2. `start()` 用 `self.pool.spawn_long(任务体, token)` 替换 `Builder::spawn`。任务体原样搬过去：构造 `ProgramCtx`、执行 `spec(&mut ctx)`、发 `ProgramRequest::Finish`、`(ctx.wake)()`。
3. 令牌：`let token = pool::CancelToken::from_source({ let c = cancel.clone(); move || c.cancelled() })`，并在 `advance()` 判定取消 / 超时、`cancel_all()` 时调用保存的 `token.cancel()`（超时路径不经过轮次令牌，必须显式置位）。
4. `Running.thread` 换成 `ticket: Option<Ticket>`。`advance()` 里的 `join()` 换成 `self.pool.poll(ticket)`，并按下面的**终态规则**判定"程序线程已离开任务体"。
5. 失败路径不变：`SubmitError` 直接走现有的 `host.fail_round(round, &format!("no program thread: {error}"))` + `kernel.fail(turn)`（`Display` 已写明原因）。不要改成排队重试：道满就是显式拒绝。
6. `shutdown()`：`pool.cancel_all()` 之后 `pool.shutdown()`（有界等待），不再逐个 join。

**终态规则（最容易踩的一条）。** `poll` 的终态结果只给一次，取走后票退休。下表每一种返回都要被 `advance()` 当作"程序线程已离开任务体"处理：

| `poll` 返回 | 含义 | 宿主要做的事 |
|---|---|---|
| `Ok(Some(Outcome::Finished { .. }))` | 程序体正常返回，`Finish` 已发出 | 按现有路径结算 |
| `Ok(Some(Outcome::Panicked(_)))` | 程序体 panic，**没有 `Finish` 消息**，`running.finished` 永远是 `None`，请求通道只是断开（`serve()` 的 `try_recv` 忽略断开） | 直接按失败结束轮次、交回 `Turn`；只认 `Finished` 会让这个调用永远留在 `running` 里 |
| `Ok(Some(Outcome::Cancelled))` | 任务在排队时被取消，**从未运行**，同样不会有 `Finish` | 同上：结束轮次、交回 `Turn`，不能等 `running.finished` |
| `Ok(None)` | 票已退休（结果被取走或被 `forget`） | 当作已结束 |
| `Err(TicketError::Foreign)` | 票来自别的池：接线错误 | 记日志并结束轮次；不要重试 |

`Outcome::Cancelled` 会在"令牌在提交之后、worker 取走之前被置位"时出现：紧停、轮次取消、Latest 覆盖旧票都会走到这里。

风险与注意：

- 程序体阻塞在 `ProgramCtx::wait_for`（`recv_timeout`）上，**必须走长道**；放进短道会占住短 worker。
- 调用出队（`next_program`）之后才提交，所以"池满"发生在内核已经发出在途许可之后：失败路径必须像现在 spawn 失败那样 `kernel.fail(turn)` 并结束轮次，不能把调用退回队列。
- `long_workers` 是全局上限（各程序之和），小于期望并发时会出现 `PoolFull`。建议按 `Limits.concurrency` × 程序数取上限，或显式接受失败；这是语义选择，由宿主核心负责人决定。
- 独占实例（`exclusive_instance`）的确认结束仍然靠"程序返回后发 `program.finished {status:"cancelled", confirmed:true}"`，池只保证令牌置位后任务体真的返回。
- 现在每个调用独占一条线程，池也是（长道任务运行期间独占）；没有把两个调用复用到一个线程上，语义不变。
- 停池之后票表仍在，`poll` 仍能取回结果（见 §3）；宿主退出时先 `cancel_all()` 再 `shutdown()`，不要指望 `shutdown` 清票。

### 5.2 `host/llm.rs` 的转发线程（现约 471–508 行）

现状：`forward_events(rx, wake)` 起一个 `hr-model-forward` 线程：收 transport 事件 → `backlog` 计数（先计数再发送）→ 转发到宿主自己的通道 → `wake.wake()`；transport 关闭通道后 drop sender、置 `closed`、再 wake 一次。`ModelRound` 持有 `rx`、`backlog`、`closed`。

**选项 A：通知直达（推荐）。** 去掉转发线程，把"计数 + 唤醒"搬到发送端。

- 现状事实（2026-12-18 的源码）：`ModelTransport` 只有**两个**实现——`HttpTransport`（`transport/http.rs:522`）与 `ScriptedTransport`（`transport/testing.rs:84`）；`ureq_backend.rs` 实现的是 `HttpBackend`（被 `HttpTransport` 调用），**不发** `TransportEvent`。发送点共 13 处：`http.rs` 9 处（`stream()` 1 处、`Worker::run()` 8 处，行 537、561、570、579、586、597、605、615、619），`testing.rs` 4 处（`play()`，行 104、116、132、143）。
- 接线点：transport 侧加一个发送端包装（例如 `EventSink { tx, backlog, closed, wake }`），在两个 `stream()` 里各建一份，交给 `Worker::run(self, request, cancel, tx)` 与 `play(script, cancel, tx)`；发送前 `backlog += 1`，发送后 `wake()`；通道关闭时 `drop(tx)` → 置 `closed` → `wake()`。
- **遗漏风险与对策**：13 个发送点必须全部改。漏掉一个的后果不是丢事件，而是**丢唤醒**——事件进了通道，宿主却睡到下一个期限，轮次看起来像卡住。对策是让包装**取代** `Sender`：`run` / `play` 的参数从 `Sender<TransportEvent>` 改成 `EventSink`，代码里不再出现裸 `Sender`，漏改的发送点就编译不过。若为了 `stream()` 里 spawn 失败那条路径保留裸 `tx`，就等于留了一个静默漏唤醒的口子。
- **关闭时机**：`stream()` 里 `tx` 被 clone 成 `worker_tx` 交给 `run`，原 `tx` 在 `stream()` 返回时 drop；通道在 `run` 返回、最后一份 sender 被 drop 时才关闭。包装必须按引用计数判断"最后一份"：只有最后一份 sink 被 drop 时才置 `closed` 并 wake，否则 `stream()` 一返回就误报关闭。
- 宿主侧：`ModelRound.rx` 直接是 transport 的 `Receiver`，`backlog` / `closed` 仍是 `Arc<Atomic…>`，由发送端更新；`pump_round` 的 `try_recv` / `backlog.fetch_sub` / `closed` 判断与 `can_advance` 完全不变。
- 风险：① 需要改 `kernel/src/transport/**`（不在本任务范围）；② 必须保留"先计数再发送"与"关通道后 drop sender → 置 closed → wake"三步；③ 发送端在宿主停止后继续发送时，唤醒仍由 `StopHandle` 的代号机制覆盖。
- 收益：每条流少一个线程、少一次跨线程转发；事件路径从"两次通道 + 一次线程切换"变成"一次通道 + 一次唤醒"。

**选项 B：常驻 worker。** 把转发循环放进长道：`pool.spawn_long(move |_| { while let Ok(event) = rx.recv() { ... } }, token)`，票记在 `ModelRound` 上。

- 风险：① 一条流长期占住一条长线程，流数超过 `long_workers` 时直接 `PoolFull`，等于把"每流一线程"换成"每流一线程但有上限"；② 现有循环阻塞在 `rx.recv()` 上，看不到令牌，取消只能靠关闭通道（要改成 `recv_timeout` + 轮询令牌）；③ 省不掉线程，只封顶线程数。
- 结论：不推荐，除非需要"限制同时存在的转发线程数"这个硬上限。

**建议：** 转发线程走通知直达（选项 A），`Body::Thread` 走池的长道。两者互不干扰，分别合入、分别测——与 `TASKS.md` 的"程序与流转发分别改，不把两项混在一个对照里"一致。

## 6. 实测

`cargo run --offline --release --all-features --example bench_pool`：两种方法跑同一个空任务，一次一个，量"提交调用前 → 任务体第一行"的延迟；两种方法按 2000 个样本一块交替，避免某一方独占机器状态。

机器：骁龙 X Elite X1E78100，12 逻辑处理器，Windows 11 26300，`aarch64-pc-windows-gnullvm`，Release。样本：每种方法 20000（另有 4000 次预热）。

| 运行 | 方法 | P50 | P95 | P99 | max | 线程创建数 | 调用方 CPU/任务 | 进程 CPU/任务 |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| 整机忙碌 59.8% | 常驻池（4 worker） | 5.6 µs | 9.5 µs | 15.1 µs | 184 µs | 4 | 8.6 µs | 14.1 µs |
| 整机忙碌 59.8% | 每任务一线程 | 53.8 µs | 83.6 µs | 139.4 µs | 998 µs | 20000 | 21.9 µs | 85.9 µs |
| `--load 4`，整机忙碌 100% | 常驻池（4 worker） | 7.0 µs | 13.5 µs | 33.0 µs | 1.58 ms | 4 | 9.4 µs | 74.2 µs |
| `--load 4`，整机忙碌 100% | 每任务一线程 | 81.6 µs | 1690.5 µs | 9535.7 µs | 202.7 ms | 20000 | 30.5 µs | 1716.4 µs |

单位：延迟为 µs，CPU 为 ns/任务。"调用方 CPU/任务"是提交线程为把任务跑起来花掉的 CPU（入队加唤醒，或创建线程）；"进程 CPU/任务"是整个进程每个样本的 CPU。单个新线程的 CPU 没有列出：调度器按时间片记账，只活 100 µs 的线程读到的是 0 或整个时间片。

结论（同一机器、同一进程、同一任务）：

- 提交到开始执行：常驻池 P50 是每任务一线程的约 1/10，P99 约 1/9；满载时尾延迟差到两个数量级（33 µs 对 9.5 ms）。
- 线程创建数：4 对 20000。池在 `Pool::new` 建 4 条短 worker，之后 24000 次提交没有再创建线程（`threads_created` 恒为 4）。
- CPU：每任务进程 CPU 约为 1/6（14.1 µs 对 85.9 µs）；调用方侧约 1/2.5（8.6 µs 对 21.9 µs）。

冷启动（`cargo test --test pool a_cold_pool -- --nocapture`，debug 构建，整机忙碌）：`Pool::new` 之后立刻提交的第一个任务 P50 39.7 µs、最大 1451.8 µs；预热后 P50 9.7 µs、P99 22.1 µs。第一个任务要等刚创建的线程起来，所以池应当在宿主启动时建好，而不是在第一次程序调用时建。

## 7. 测试覆盖

`kernel/tests/pool.rs`（22 个，全部解析期望）：

| 情形 | 测试 |
|---|---|
| 冷启动与热启动的开始延迟 | `a_cold_pool_starts_its_first_task_later_than_a_warm_one` |
| 同实例排队（开始顺序 = 提交顺序、队列深度、高水位） | `one_instance_runs_what_it_accepted_in_submission_order` |
| 池满（短道排队有界、长道拒绝、拒绝原因） | `a_full_lane_refuses_with_its_reason` |
| 长任务长期占用不饿死短回调 | `a_long_task_holding_its_thread_does_not_starve_short_callbacks` |
| 取消（排队中 / 执行中 / 调用方令牌 / 已取消令牌提交） | `a_queued_task_that_is_cancelled_never_runs`、`a_running_task_leaves_when_its_token_is_set`、`a_token_cancelled_by_the_caller_stops_what_it_was_submitted_with` |
| 同一任务多次取消只计一次 | `cancelling_one_running_task_several_times_counts_it_once` |
| 跨池的票被拒绝且不改动任何东西 | `a_ticket_of_another_pool_is_refused_and_changes_nothing` |
| 三种终态各只给一次（Finished / Panicked / Cancelled） | `a_terminal_outcome_is_handed_out_once_whatever_it_is` |
| 紧停（零空闲线程时仍能取消并回收） | `a_pool_without_an_idle_thread_still_cancels_and_reclaims`、`cancel_all_stops_everything_and_keeps_the_pool_usable` |
| 预热后不再创建线程（按创建计数断言） | `a_warm_pool_never_creates_a_thread_again` |
| shutdown 后提交被拒、有界等待 | `shutdown_refuses_new_work_and_reclaims_the_threads`、`shutdown_waits_a_bounded_time_for_a_task_that_ignores_its_token` |
| panic 不杀死 worker | `a_panicking_task_is_reported_and_its_worker_survives` |
| 四种调用方语义 | `usage_*` |

`src/pool.rs` 里还有一个单元测试 `a_round_cancellation_reaches_a_pool_token`，验证 `programs::Cancellation` → `pool::CancelToken` 的桥（`Cancellation::cancel` 是 crate 内部可见，外部测试拿不到）。

## 8. 已知问题与没做的

- 没有改 `kernel/src/host/**`、没有改程序语义、没有新增依赖；接入由宿主核心负责人完成。
- 令牌是协作式的：不轮询的任务只能靠 `shutdown` 的有界等待与 detach 处理，池不能杀死线程。
- `poll` 的终态结果只给一次；不轮询的票会留在票表里，需要 `forget` 或最后一个 `Pool` 克隆被 drop 才释放——`shutdown` 不清票表（停池后仍要能取回结果）。
- 长道线程按需创建：长道的第一个任务包含线程创建成本（与短道不同，短道在 `Pool::new` 一次建好）。
- 指标只有合计与最大值，没有直方图；需要分布时由调用方自己计时（`bench_pool` 就是这样做的）。
- 没有优先级、没有工作窃取、没有定时任务；跨进程与跨机器没有验证。
- 池不替调用方做任何串行化：把并发语义交给池处理是接入时最常见的错误。
