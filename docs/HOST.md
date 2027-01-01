# 宿主（T04）

本文说明 `kernel/src/host/` 的宿主：调度驱动、轮次生命周期、设备桥、预卷、紧急停止、事件发射，以及留给 T05（模型轮）的接口。契约来源是 `docs/ARCHITECTURE.md` 第 5、6、7、9、10 节与 `docs/KERNEL.md`；本文只写宿主现在怎么工作。

代码位置：

| 文件 | 内容 |
|---|---|
| `host/mod.rs` | `Host`、`HostDeps`、`step`、`next_wake_us`、`run`、`estop`、轮次入口、事件发射 |
| `host/round.rs` | `RoundTable`、`RoundState`、阶段、效果账本、取消令牌 |
| `host/device_bridge.rs` | 内核作业 → 适配器请求 → 回执 → `job_done`；提交点安全评估 |
| `host/program.rs` | `ProgramRunner`、`InProcRunner`、`ProgramCtx`、托管运行器 |
| `host/program/tools.rs` | 宿主内置工具程序 `any_click` / `track_click` 与工具状态 |
| `host/preroll.rs` | 预卷：采集计划、时间轴、编码线程池、`PreparedBlock` |
| `host/scene.rs` | 来自适配器 `scene` 与 `event` 的场景状态 |
| `host/config.rs` | `HostConfig` 的最小可序列化定义 |
| `host/testing.rs` | `RecordingDevice`、`RecordingOutput`、合成帧源 |
| `host/llm.rs`、`host/intents.rs`、`host/assembly.rs` | T05 的模块占位 |

执行组件的生效边界、批内急停、共享模型额度和多设备用法见[Trigger 的执行组件和并发边界](TRIGGER-EXECUTION.md)。

## 1. 线程模型与不变量

- **单一写入者。** `Host` 独占 `Harness`（内含 `Kernel`）。只有宿主线程调用内核；适配器、程序、传输层都不碰内核。
- **时间注入。** `Host::step(now)` 的 `now` 由调用方给出（ARCHITECTURE I5）。宿主线程不 sleep、不做阻塞 I/O、不等模型或设备；`Host::run` 只在 `StopHandle` 上等待，它由 `kernel/src/wait.rs` 的 `DeadlineWait` 实现（Windows 上是高分辨率可等待定时器，其它平台是条件变量，见 `docs/WAIT.md`）。P09-9B 在 `Host::run` 层为临近的真实期限加了一个有界混合等待（见下文）：`DeadlineWait` 原语本身仍完全阻塞，不自旋；`run` 先阻塞到绝对期限前最多 4ms，再用 `spin_loop` 覆盖最后窗口并每次检查 wake/stop 代号，以吸收 Windows 高分辨率定时器的调度完成抖动（M1）。空闲 `None` 期限、长周期主体仍是阻塞等待；通知或 Stop 到达立即结束自旋并走上行 `step` 路径，不丢唤醒、不延迟停止。视觉帧解码后的发布复核是 `step` 内新增的读取注入时钟之处（见下文 track 生产者）；连同既有流 drain，其余 step 工作仍使用入口 `now`，避免把解码前的入口时刻当作发布时刻。
- **唤醒而不是轮询。** `next_wake_us` 只返回**仍在未来**的真实定时器（见第 2 节）；其余进展靠唤醒：设备回执由 `DevicePump` 线程（`hr-device-pump`，设备 I/O，不碰内核）排空并唤醒，程序消息由 `ProgramCtx` 唤醒，传输事件与面板请求调用 `Host::wake()`。唤醒用代号（generation）记录：`run()` 在**每一步之前**读取代号，`StopHandle::wait(timeout, seen)` 先比较代号再阻塞，所以落在 `step` 期间、取期限之后或进入等待之前的唤醒都会让下一次等待立即返回。
- **不忙轮询。** 没有到期触发器、没有在途轮次、没有在途设备请求时，`step` 不向设备发任何请求（启动时的一次 `scene` 除外）。
- **提交点复查。** 每个效果在真正提交前由设备桥同步复查权限、时效与最终验证（I6）；结果不缓存。
- **设备动作。** 设备桥在建立会话时读取一次 `hello.caps.ops`。清单非空时，只向设备发送列出的 `act` 操作。按翻译后的操作名核对，缺少支持时在命中测试和确认前返回一条 `effect.rejected`，不发送设备请求。省略清单或空数组沿用旧设备行为。无法解析出任何操作的非空声明不允许动作。宿主本地输出、独立的 `release` 和急停不依赖此清单。设备能力不能授予权限。
- **不可回滚。** `uncertain` 的回执永不重放（I7）；紧停后不再发射新轮次。

`HostDeps` 提供设备（`Arc<dyn adapter::Device>`）、模型传输（可选）、事件总线、程序注册表与时钟（供 `run`、流 drain 和解码后发布复核使用）。`model: None` 时宿主不发起任何模型请求，纯程序 Trigger 照常运行。

**宿主拥有自己的唤醒句柄。** `Host::stop_handle()` 返回可克隆的 `StopHandle`；设备泵、程序线程、传输与面板都唤醒这同一个句柄。`Host::run()` 不接受外部句柄参数——传入外部句柄会让泵与宿主脱钩。调用方通过 `stop_handle().stop()` 停止循环、通过 `.wake()` 唤醒它。

`StopHandle` 用 `DeadlineWait` 管理唤醒和停机，克隆之间还共享首次请求的停机原因。`wait(timeout, seen)` 仍返回 `()`（`WaitOutcome` 不出现在宿主的公开 API 里）。所有克隆共享一个代号、一套内核句柄，最后一个克隆销毁时关闭。宿主只有一个等待线程，所以 `DeadlineWait` 关于“多等待者共用一个实例”的限制不适用。

## 2. 宿主循环

```rust
pub fn step(&mut self, now: u64) -> usize   // 一次非阻塞推进，返回本步开始的轮次数
pub fn next_wake_us(&self) -> Option<u64>   // 最早该醒来的时刻
pub fn run(&mut self)                       // 在 StopHandle（DeadlineWait）上等待，直到宿主自己的句柄停止
pub fn deliver(&mut self, event, now) -> usize  // 外部 / 信号 / 条件事件入口
pub fn estop(&mut self, reason: &str)       // 紧急停止
```

一次 `step(now)` 按固定顺序做六件事：

1. **收设备消息**：把适配器回执交给设备桥结算，把 `scene` 与 `event` 折进 `SceneState`，把适配器主动发来的 `estop` 转成宿主紧停。
2. **调度**：`Harness::ready(now, admit)` 产生本步到期的 `Turn`。`admit` 只在配置了模型传输时放行模型轮；没有模型时不发射模型轮，也不计入准入。
3. **分发**逐项交接 `Turn`，由轮次表按目标类型分叉。批中急停的剩余项直接归还内核，见第 9 节。
4. **排空内核事件**：`Kernel::drain_events` 的配置事件转成 `trigger.created` / `trigger.config_changed` / `trigger.state_changed` / `trigger.finished`。
5. **结算**：Kernel Program 轮的单次调用终结后 `collect_result`；没有运行器的程序队列被排空并失败。
6. **派发效果**：设备桥 `dispatch_next` 直到没有就绪作业。

调度（第 2、3 步）会重复到本步内没有“到期且可启动”的项为止：驱动阶段里结束的轮次会解除实例的在途上限，或让实例进入等待 Grace 轮的状态，下一遍调度在**同一步**里把它们启动；释放并发/语音名额时，因该名额被拒的等待也在同一步重新提供（见下）。`step` 返回时，调度器在 `now` 已经没有可启动的项。某一遍没有启动任何轮次并不等于被拒绝——这正是“驱动阶段让新项到期”的常态，所以只要还有可启动的项就再跑一遍；只有**连续两遍**都没有启动轮次，才是宿主解释不了的拒绝：此时把这些项推迟 10 ms 再试（不按配额时隙推迟，避免把 Grace 轮停摆一分钟），并且每步最多 64 遍。

`run()` 的循环是：先读取代号 → `step(now)` → 宿主已紧停则退出 → 取期限 → `wait(deadline, seen)`。代号在 `step` **之前**读取：`step` 期间到达的唤醒会改变代号，随后的 `wait` 立即返回，下一轮 `step` 消费它。停止落在 `step` 期间时，循环再走一步，由 `step` 把它转成 `estop("stop handle")` 并结算内核里剩下的东西，然后才退出。P09-9B 的混合等待以进入等待时取得的 `Instant` 加 `remaining` 得到**绝对**自旋目标（绝非再次 "now + spin"，否则定时器本身回得晚时会额外延迟）：剩余时间 >4ms 时先 `StopHandle::wait(remaining-4ms, seen)` 阻塞，返回后若代号未变且未停止则自旋至绝对目标或到 wake/stop 代号变化；剩余 ≤4ms 直接自旋到目标。到期已在等待中超过则不再自旋，直接进入下一步；每次自旋步只检查代号/停止和单调时钟。单步结束后 `next_wake_us` 若已到期（remaining 0）立即下一步，不等待。

紧停之后的 `step` 只做结算：不再调度、不再计划采集、不再发布帧、设备泵保持空闲，只把紧停留下的轮次与内核流收尾。已提交给设备泵的请求按桥的紧停规则被拒绝。

`step(now)` 消费掉所有**到期且可推进**的项，所以 `next_wake_us` 只返回**仍在未来的真实定时器**（`at > now`）：到期的时隙、到期且可启动的 Grace 轮、预卷时刻、轮次的时效期限、运行器调用期限与队列重试都在 `step` 里处理。无法推进的项（被拦住的 Grace、无期限的在途轮次、等待设备回执、等待程序消息）不会被提供：

**模型轮的纯内部收尾（Phase15 候选）：** 既有 `step`/`drive`/`llm::pump` 规则不变：每个 pass 的 `drive` 照常对每个在途轮按旧规则做一次有界排空或状态推进，既有 due/idle 多 pass 也可在同一 step 内多次泵各轮。Phase15 新增的只是：在最后一次 `drive` 后若此刻无到期可启动项，且**所有**在途模型轮均为 clean（列表非空；仅 Draining/Committing、非 aborted/cancelled、无 calls/pending calls/macros/held/barrier/deferred/after deferred、settled、`can_advance`），`step_inner` 才在同一 `now` 额外追加最多 2 个完整 pass，让这些轮完成 Draining→collect→Committing→commit→Done，事件时间戳提前到本次 now，`next_wake_us` 不再为它们提供 `now + 1`。**任何 Streaming/积压/等待 tool 或 effect/blocked/aborted 轮存在时 guard 为假，不追加 Phase15 extra pass，保持既有路径**（长积压轮仍每 pass 至多排空一批、封口动作不被 extra pass 提前；本 step 才由 Streaming 转 Draining 的 clean companion 不会被 extra pass collect/commit；但 step 入口已 Draining/Committing 的轮仍按旧首 pass 规则可 collect/commit 一次，若既有 due/idle 多 pass 发生也可能按旧规则继续）；详见 `docs/HOST-LLM.md`。

- Trigger 的 `next_due_us` 与到期的 `expires_at_us`；
- 预卷的下一个采集时刻；
- 轮次的动作硬截止（`action_deadline_us`：validity 从 opportunity/最早证据锚起算，并与各证据 `max_age_ms` 的截止取早；替代旧的 `fired_us + max_age`）；
- 运行器自己声明的调用期限（`ProgramRunner::next_deadline_us`）；
- 队列满后的重试时刻（`programs.retry_us`，间隔随尝试次数翻倍）；
- 被准入拒绝的到期项的惩罚时刻（见下）。

`step` 之后仍然“到期且可启动”的项，只可能是在 `step` 之外（`deliver` / `register` / `dispatch` / `signal_tool`）才变得可启动的；`next_wake_us` 为它提供 `now + 1`，保证它不会因为期限被过滤而永久停摆。**被准入拒绝**的到期项不算可启动的项：宿主记下它、拒绝原因、生效配置版本、generation、当时的准入名额释放代号（`Kernel::admission_release_epoch()`）和重试时刻；在那之前调度器不会再次提供它。

**三类等待，各自的唤醒出口。**

- **并发名额 / 语音槽位**（`Refusal::Concurrency` / `Refusal::Voice`）：没有时间唤醒（`Deferred.at = None`），只由槽释放或状态变化唤醒。轮次结束（`finish_round` / `fail_round`）或驱动中轮次关闭使释放代号变化后，只因并发名额或语音槽位被拒的等待立即从推迟表移除，下一遍调度在释放时刻重新提供它，不按配额时隙轮询，也不清空配额/额度/时钟原因的等待；若槽位已被别的轮次拿走，重新提供时再次被拒并按当次原因重新停靠。
- **配额 / 额度 / 提额**（`Refusal::Rpm` / `Refusal::VoiceQuota` / `Refusal::Boost`）：按**拒绝原因对应的池**取真实退款时刻（`Admission::next_refund_for`：RPM 只看 normal 池；语音额度只看 voice 池；提额只看仍有效且属于该 handle 的 boost 下的 normal/extra 池，已到期或撤回的 boost 不再用 extra 池的历史起点提前重试）。有真实退款时按它唤醒（`now < 退款时刻`，亚毫秒退款不被统一 1 ms 下限推迟，只把严格未来的下界设为 `now + 1 µs`）；该池没有已记录的起点时才退回 `now + (60 s / base_rpm).clamp(1 s, 60 s)`（至少 1 s，避免极高 `base_rpm` 退化为毫秒轮询）。
- **时钟倒退**（`Refusal::Clock`）：没有定时轮询，也没有回退时隙；等待记 `at = None`（拒绝原因 `Clock`）。在 `Kernel::admission_clock_floor_us()`（内核时钟与准入时钟已见时刻的最大值）被 `now` 追平之前，该到期项保持到期但不发射、不扣费；已发射的 `admission.wait` 仍为 `wait: true`，`waited_us` 从计划 due 算起。`next_wake_us` 提供这个恢复时刻；第一个 `now >= admission_clock_floor_us()` 的 `step` 在调度前丢弃该 Clock 等待并立即重新提供，由调度器在同一步启动或按真实原因（如 RPM）重新停靠，因此时间恢复后不会滞留或漏掉后续周期。

`defer_unexplained` 的 10 ms 回退只给无法解释的到期项；已有 `at = None` 的并发/语音槽位或时钟等待被原样保留并继续遵守各自的释放/恢复出口，不改写拒绝原因，也不降级成 10 ms 轮询。

**帧变化 watcher 的本地停靠。** `frame_change` 的 settle/max-wait/anchor 决定由 `host/change_watch.rs` 按订阅者保留一个有界的最新合并项，经定向 `Kernel::deliver_frame_change_to` 走同一准入；它不进入 `Deferred` 表，但遵守同一 no-spin 合同。并发/语音槽位拒绝只在释放代号变化时重试（同代不轮询）；时钟拒绝只等 `Kernel::admission_clock_floor_us()`；RPM/语音额度/提额拒绝在 `model_pool_refund` 证明真实满池退款（或有新的可用 burst）时按该真实时刻唤醒。`model_pool_refund` 无法认证满池（预留投影，或它不能认证的 boost 情况）时，宿主在**拒绝当下**记录绝对回退 `now + (60 s / base_rpm).clamp(1 s, 60 s)`（`base_rpm=30` 时 2 s；下界 1 s 防止 `base_rpm` 极高如 60,000 时退化成毫秒轮询，与上面的 Host 回退同一公式）。在它之前 `flush_change_events` 和 `next_wake_us` 都不再提供该样本。该绝对时刻随等待项保存，绝不在后续查询中用新的 `now` 重算，所以按 `next_wake_us` 往返不会滑期；到点只做一次真实准入尝试，仍被拒则记下新的绝对回退并保留原 `since_us`，`admission.wait.waited_us` 连续累计。新样本合并进同一版本不清等待起点，也不越过已有停靠项；`next_wake_us` 仍取其他 watcher 定时器、其他到期/高优先级项与真实退款的最小值，停靠的帧变化项不抢占也不推迟它们。

**FrameChange 的合法 tick 回执（保留契约）。** 此内核版本的定向 `FrameChange` 仍走非 `event_source` 的 scheduled 准入通道；每次**真实**准入拒绝会同时产生该订阅者的 `admission.wait` 和一条配对的 `trigger.tick`（`outcome=admission_wait`、`reason=global_admission`），并增加 `ticks_admission_refused`——W1 raw seq396/397 的配对即此既有合法回执。no-spin 合同不要求零 tick：停靠期间没有 offer/拒绝，故不新增 `admission.wait` 或 tick；释放后的原因转移与每次到点回退重试各恰配一条 tick，成功重试不产生新 tick。不要用把 `FrameChange` 设成 `event_source` 的方式抹掉这个合法回执。

**同一步内的真实原因转移。** 一次释放后的重试是真实的第二次准入尝试：若同一个等待先在趟初因并发/语音槽位被拒、同一步驱动释放槽后再次被提供，而当时只剩 RPM/语音额度不足，它会先记一条 `concurrency limit reached`（或语音槽位）再记一条 `per-minute quota spent`（或语音额度），两条 `admission.wait` 都带同一等待起点，获准的轮次才扣费一次；这不是轮询，槽持续占用期间不会按配额时隙重复出现。

**被准入拒绝的到期项保持到期，自身上限/follow 依赖则按 missed 记账。** 内核只在轮次被准入之后才推进 Periodic 的 `runtime.base` / `tick` / owed（D-2）：被全局准入拒绝的轮次不 `fires += 1`、不扣 RPM、不消耗 `max_fires`，重试成功时只扣一次，其 opportunity 保持原 due（`round.timeline.admission_wait_us` 如实计等待，validity 也从该 opportunity 消耗）。达到在途上限（`effective_max_inflight`）或 follow=true leader 尚未结束时，该 due tick 不再静默消失：按 `schedule.missed` 记 `trigger.tick`（skipped/coalesced/owed），`Kernel::tick_ledger(h)` 给出 opportunities/fires/skipped/coalesced/admission_refused/owed_pending/trailing_pending；守恒关系为 `opportunities == fires + skipped + coalesced + owed_pending + trailing_pending + current_pending`。`coalesce` 至多保留一个最新 trailing，`catch_up` 的 owed 保留原始 due 且有界，每 pass 最多起一个 owed/trailing，仍受 cap/全局准入/validity 约束。**Host 广播的事件机会（Condition / Signal / External）有独立的、有界的 latest-wins pending offer，不是 at-least-once 队列。** `deliver`/`Kernel::deliver_with` 遇到单个 Trigger 的 `effective_max_inflight` 已满或全局准入暂时拒绝（Concurrency / Rpm / Voice / Boost / Clock，以及目标为 LLM 时 Host 暂未配置模型可用）时，可为该 Trigger 保留至多 **一个**仍成立的最新机会：原 `opportunity_us`、payload 最新值、原 `limits.expires_at_us` 与配置版本/代次/权限/场景约束都不变，绝不刷新旧机会的 validity/evidence；期限为 `min(expires_at_us, opportunity_us + 60s)`。新机会覆盖旧 pending（旧记 `merged`，不启动、不扣费）；Condition 的 Rising/Falling 观察值反转则取消 pending（`condition_reverted`），Both 的相反边沿以最新边沿覆盖旧边沿。Capped 时不调用准入、不按 step 轮询，等该 Trigger 的在途释放；准入拒绝时走现有真实 release/refund/clock 唤醒；期限到由 `next_wake_us` 唤醒并丢弃。每次重试都重新检查版本/代次/权限/过期/目标/场景并重新走同一 choose/admit（不绕准入、不重放启动前历史）；只有真正成功启动才 `fires += 1`、扣一次费，开始后的 Effects 仍只按原轮次执行。`Kernel::event_ledger(h)` 给出 `offered / admitted / merged / dropped / pending / pending_since_us / pending_superseded`，守恒 `offered == admitted + merged + dropped + pending`，与 Periodic `TickLedger` 完全分开；事件拒绝不再增 `ticks_admission_refused` 或发 `trigger.tick`。终态 drop 的原因至少含 `pending_expired`、`expired`、`condition_reverted`、`exhausted`、`config_changed`、`stopped`、`revoked`、`target_unavailable`、`host_unavailable`、`scene_changed`、`estopped`、`restarted`，用 `trigger.event` 回执（`merged` 只有 `merged_into`，不伪造 `round.aborted`）。`checkpoint` 不保存 pending 队列或 payload；恢复时先丢弃（回执 `dropped/restarted`）再显式 resume，绝不补发旧事件。语音专路 `deliver_external_to` 与模型/工具同步 sender 路径没有 kernel pending（保持原一次性回执语义，语音仍由 Host 自己的一处 queue 管）；Periodic 的 owed/coalesce/catch_up 机制不变。**热改 `source` 的 rearm 保账。** `Kernel::replace_config`（及 `tg set` 等宿主路径）改动 `source` 任一字段（`period_ms`/`jitter_ms`/`first_ms`/`kind` 等）时，新 source 只重排 phase 状态并保留 `last` 单调守卫；累计 `opportunities`/`fires`/`ticks_skipped`/`ticks_coalesced`/`ticks_admission_refused` 与事件账本 `offered`/`admitted`/`merged`/`dropped` 必须跨 rearm 保留，不能因重装 runtime 归零。旧运行时仍在 `owed`/`owed_due`、`pending_due`、`trailing_due` 中的机会在新 schedule 生效前结算：新策略为 `skip`/`catch_up`（或新 source 非 periodic）时按旧窗口 due 记入 `ticks_skipped` 并逐条（至多 128 条）发 `trigger.tick` outcome=skipped、reason=config_changed；新策略为 `coalesce` 且新 source 仍为 periodic 时记入 `ticks_coalesced` 并发 outcome=coalesced、reason=config_changed（`merged_into` 为新 source 首个 due）。旧 owed 不转入新周期，收据前缀截断时计数仍以 `Kernel::tick_ledger(h)` 为准；守恒 `opportunities == fires + skipped + coalesced + owed_pending + trailing_pending + current_pending` 跨 rearm 始终成立。`missed` 策略热改而 source 不变时保留原结算路径。

**CatchUp 债务预算与 `trigger.tick` 观测前缀。** `schedule.max_catch_up` 上限为 65536，与 checkpoint 单槽债务格式上限一致；创建、注册与 hot edit 均以 `schedule.max_catch_up.ceiling` 拒绝更大值。运行时在准入时另按 live 已配置槽位汇总 `owed` 债务，跨槽合计不超过 1,000,000（与恢复格式全快照上限一致），单槽同时受 65536 与剩余 `max_fires` 约束；超过预算的 missed 机会记入 `ticks_skipped` 与账本计数，但不生成 owed 条目，`Kernel::tick_ledger(h)` 仍精确守恒。每次 settlement（after_fire、blocked 的 skip/coalesce/catch_up、fresh Coalesce 吸收旧 trailing、missed 策略热改与 source 变更 rearm 的旧 pending 结算、每个终态槽的终态结算）最多发出 128 条 `trigger.tick` 观测，取原始 due 顺序的确定性前缀；fresh Coalesce 吸收旧 trailing 时那 1 条 coalesced 也计入同一个 128 预算。该观测前缀不再与每条 owed 一一对应：未出现在 `trigger.tick` 中的机会仍准确记入账本与债务，消费者应以 `Kernel::tick_ledger(h)` 与恢复后的 owed 为准，不能把 `trigger.tick` 条数当作 missed/owed 机会总数。实例进入终态（`expired`/`exhausted`/`revoked`）或停止发射（fire-only stop、自然结束）时，其不可偿还的 CatchUp 债务在转换处一次性结算：`owed` 清零、`owed_due` 清空，`max(owed, owed_due.len())` 仅作为内存态计数不一致时的防御性取大计入 `ticks_skipped`（restore 拒绝非空 `owed_due` 长度不等于 `owed` 的快照，空的 legacy 列表按 `owed` 展开），按原始 due 顺序最多发出 128 条 `outcome=skipped` 收据，`reason` 为 `expired`/`exhausted`/`revoked`/`stopped`；重复 `end`、已 Draining 终态、无债务与非 CatchUp 槽不重复记账或发事件。该清理释放 1,000,000 跨槽预算并使终态槽导出快照不再携带死债。升级前已保存的旧快照中，终态/自然停止/fire-only stopped 槽若带 `owed`/`owed_due`，restore 按原样保留，不静默改写历史；这些死债在槽复用或删除前仍占跨槽预算（新存活 CatchUp 槽的 room 相应减少），升级后的新终态结算只阻止新增死债。65536/1,000,000 上限与旧快照 fail-closed 规则未变，新快照保持可恢复。`checkpoint` 恢复时若旧快照配置 `max_catch_up > 65536` 会 fail-closed 拒绝（`schedule.max_catch_up.ceiling`）；恢复格式及其上限未变。

**模型并发的严格真实前缀。** 每个轮次仍以它实际装配/发出的不可变前缀为 commit parent；没有把迟到轮输出重挂到较新 head 的融合路径。周期模型 `context.follow=true`（默认）现在是单 leader 依赖链：leader 提交/终止前后续 tick 按 `schedule.missed` 入账，不再并发同 base 后 stale-abort；leader 提交后的下一轮实际请求包含其输出。`schedule.max_inflight`（周期默认 4，其他默认 1）仍是不可绕过的在途硬上限，主要服务 `context.follow=false` 的显式 sibling 路径。follow=false 同锚点、无 edit 的并发/顺序轮可各自提交 sibling 并移动 mapped head（适合独立采样高帧率 Trigger），但锚点已非当前 head 祖先时仍受 ancestry/edit barrier 约束。非周期事件重叠、`edit`/`set_head`/恢复 `save` 或意外外部分支仍要求 exact head：commit 在 `turn.take()` 前 fail-closed stale abort，winner 保持 mapped head/chain，迟到输出不写入、效果不重放。详见 `ARCHIVE-HOST.md §7` 与 `CONFIG.md`。

**在途工作本身不产生期限。** 只有设备回执、程序消息、传输事件或面板请求才能推进的轮次没有期限：`next_wake_us` 返回 `None`，宿主睡到被唤醒。每个这样的生产者都必须唤醒：`DevicePump`、每个 `ProgramCtx`、T05 的传输转发与面板回调（`Host::wake()`）。`clock.idle_wake_us` 非零时按它兜底。

`Harness::deadline` 会跳过暂停、排空、次数用尽或达到并发上限的待确认轮。它仍可能为等待模型容量的确认轮返回当前时钟。宿主用 `step` 消费可启动的确认轮，只把未来的调度时刻作为睡眠期限，避免空转。

## 3. 轮次生命周期

`RoundTable` 为每个在途轮次保存：内核 `Turn`、发射时的配置快照（`Arc<TriggerConfig>`）、配置版本、取消令牌、`timing::RoundTimeline`、效果账本、文本块、续订意图。

```
Preparing → Executing → Draining → Committing → Finished
                                          ↘ Aborted
```

| 入口 | 作用 |
|---|---|
| `Host::begin_round(turn, now) -> RoundId` | 接管调度器发出的 `Turn`，发射 `round.started` |
| `Host::round(id)` / `Host::round_mut(id)` | 读写轮次状态（阶段、时间线、账本、文本、续订） |
| `Host::finish_round(id, decision, now) -> Outcome` | 轮次效果排空后把 `Turn` 以决定交回内核，发射 `round.finished` |
| `Host::fail_round(id, reason, now)` | 断流、取消或紧停：`kernel.fail`，发射 `round.aborted` |

模型轮与程序轮共用同一个生命周期，只有“执行”一段按目标类型分叉（I3）：

- `Target::Llm` → 模型轮，由 T05 驱动；
- `Target::Kernel(b)` → 宿主自己执行一个内置动作：`invoke_kernel` 打开本地轮次，设备桥派发，单次调用终结后 `collect_result`；
- `Target::Program(_)` / `Target::Function(_)` → `enqueue_program` 进入程序队列，由运行器出队执行。

`Phase::Draining` 的轮次在账本排空（`EffectLedger::drained`）时自动转入 `Committing`。

## 4. 设备桥

`DeviceBridge` 是唯一与设备通信的地方，对每个内核作业做四件事：

1. **翻译**：内核 `Action` → 适配器请求。内核坐标是物理像素，适配器要视口 CSS 像素，桥按场景的 `dpr` 换算。每个 `act` 带当前场景 `epoch`（以及计划依据的 `revision`）与剩余时效预算 `ttl_ms`；适配器在两个校验点复核 epoch/revision 并在不匹配时拒绝。
   对直接给出的物理坐标，桥先按设备报告的视口检查每个点，拖动包含起点和终点。物理宽高分别为 `round(视口 CSS 宽高 × dpr)`，左上角为零，右边界和下边界不包含在内。任何有限正数比例都有效。发送时将坐标除以 `dpr` 并保留小数。例如宽度为 640、比例为 2 时，物理列 1279 对应 CSS 坐标 639.5，列 1280 会被拒绝。图像像素中心的换算另见 [坐标约定](COORDINATES.md)。
2. **安全评估**：在提交点调用 `security::evaluate(request, scene, context, policy)`，不缓存结果。`Deny` 与没有批准的 `Confirm` 不发设备请求，作业以 `Submission::Failed` 收尾并发射 `effect.rejected`（带规则编号）。
3. **发送**：请求入队即返回（`Submission::InFlight`），桥记住适配器票据与内核票据的对应关系。
4. **结算**：回执到达时 `Kernel::job_done`，内核回执缓冲随之写入；`applied` / `rejected` / `uncertain` 分别发射 `effect.applied` / `effect.rejected` / `effect.uncertain`。

翻译表（§7 的十四个 op）：

| 内核 `Action` | 适配器请求 |
|---|---|
| `Click{x,y}` / `ClickObject` | `act click`（`at` / `object_id`） |
| `DblClick` / `DblClickObject` | `act dblclick` |
| `Type{text}` / `FillObject` / `FillAt{x,y,text}` | `act fill`（对象或坐标；`Type` 没有目标，被拒绝） |
| `Press{code}` | `act press`，`text` 为键名 |
| `KeyUp{code}` | `act key_up` |
| `HoldKey{code}` | `act hold_key` |
| `HoldButton{button}` | `act hold_button`，`text` 只支持 `left`、`right` 和 `middle` |
| `ButtonUp{button}` | `release`，只释放指定的左、右或中键。两种按钮动作的 `x1`、`x2` 都在派发前拒绝，不影响已按住的中键 |
| `Move` | `act move`（`restore`） |
| `Drag` | `act drag`（`from` 起点 + `at` 终点） |
| `DragObject` | `act drag`（`object_id` 源 + `at` 终点）。声明 `target_visible` 时，来源对象和放置坐标都必须可见。 |
| `Scroll` / `ScrollObject` / `ScrollAt{x,y,dx,dy}` | `act scroll`，`text` 为 `"dx,dy"`（对象或坐标；`Scroll` 没有目标，被拒绝） |
| `Hover` / `HoverObject` | `act hover`（对象；`Hover{x,y}` 没有目标，被拒绝） |
| `Focus{window}` | `act focus` |
| `VirtualClick{window,x,y}` | `act virtual_click` |
| `Speak` / `Display` / `Announce` | 宿主 `OutputSink`（适配器协议没有语音与 HUD 通道） |
| `Capture` | `capture` 请求 |

键码是内核的不透明 `u8`，适配器要键名：桥按 Windows 虚拟键表给出名字，未知码写成 `code:<n>` 让设备拒绝，而不是猜。

**不在适配器协议里的效果。** `speak`、`display`、`announce` 走宿主的 `OutputSink`；`capture` 变成一次 `capture` 请求；`button_up` 变成一次 `release` 请求。三者都在提交点做同样的安全评估。

**缺目标的请求不发。** 协议要求 `fill` 指明对象或坐标，`hover` 指明对象，`scroll` 指明点或对象。内核的坐标形式（`Type`、`Hover{x,y}`、`Scroll{dx,dy}`）没有这些目标，桥**拒绝**并给出明确原因（`effect.rejected` 的 `reason`），作业按失败收尾，不发半截请求。`FillObject` / `ScrollObject` / `HoverObject` 是精确形式；坐标 `Drag` 自 T-DRAG 起带 `from` + `at`，`FillAt` / `ScrollAt`（T03c）带坐标目标，三者都完整发出。`FillAt{x,y,text}` 译成 `act fill` 的 `at`（不带 `object_id`）；适配器在该点取最上层命中的真实 DOM 元素，按对象目标同一套可见/阻挡/可填写/命中检查校验后再填入，拒绝码见 `docs/ADAPTER-PROTOCOL.md`。`fill` 预检还拒绝原生只读（`readOnly === true`，不含 `aria-readonly`/`contenteditable`）的可填文本控件，以及按 Chrome 的 `aria-disabled` 生效规则禁用的文本控件（从自身到祖先第一个非空声明只转小写、不裁剪空白，仅精确 `false` 启用并可覆盖更高的 `true`，其它值禁用；空串/裸属性视为未声明，继续继承）。两类都是 `blocked_target`，不等待 Playwright 超时。该限制只属于 `fill`，`click` 等其它动作对这类控件仍按原规则可操作。

**安全审批的覆盖范围。** `security::EffectRequest::digest()` 覆盖 `op`、`at`、`from`、`object_id`、`button`、`hold_ms`、`count`、`text`、`destination`、`target`、`drop_target`。坐标拖动把起点放进 `from`、终点放进 `at`，所以只改终点也会改变批准所绑定的摘要（`a_drag_approval_binds_to_the_whole_action`）。对象拖动没有起点坐标，只有 `object_id` + 终点 `at`。

**饱和与过期观测。** `device.max_pending` 满时拒绝新作业；`device.scene_max_age_us` 非零且观测超过它时拒绝计划效果。

**与安全引擎的对应。** 引擎的 `EffectOp` 没有 `hold_key`、`hold_button`、`focus`、`virtual_click`：桥分别按 `KeyDown`、`Click`（带按钮）、`Move`、`Click` 评估，能力位与元素规则按最接近的语义生效，失败方向偏严。适配器协议没有命中测试消息，因此元素绑定的指针效果默认被 S20–S23 拒绝；宿主要么装一个 `HitTestHook`（由设备或宿主实测），要么在 `HostConfig.security.policy` 里显式关闭这些规则并承担后果。

**时效与声明式最终验证。** 时效由内核在 `dispatch_next` 的提交回调里复查（`validity.max_age_ms` → `Stale`）；`validity.guards` 的最终验证由宿主在 `Host::sync_guards` 中按生效配置安装。宿主在注册返回前和每次 `dispatch_effects` 开头同步；因此在途轮次排空后才生效的 `tg set`、复制、换代、暂停/恢复、目标程序修订变更与撤权，都会在下一动作的最终检查前更新到新 Handle/配置版本。`validity.guards` 只绑定内核动作入口：通配 `*` 与指定入口同时命中时，`guard_bindings(h)` 给出该入口的全部声明，宿主合成的回调按声明顺序逐项检查，任一项 `Deny`/`TimedOut` 即停止且不执行后续项，全部通过才调用一次 `Permit::submit`。旧式 `Kernel::set_guard` 只是未声明入口的手工整方法回调，不能覆盖或满足声明检查；旧 `next_job` 拉取路径也会对声明入口保持关闭。**`any`/`track` 委托也受调用者守卫约束：** 工具动作轮记录经认证的调用者 Handle；在保留的视图/候选或追踪目标解析成最终 `Action`、取得资源之后，内核先检查 job source（工具 Trigger）自身的声明/手工守卫，再检查调用者当前生效的全部声明、配置版本与权限快照，两方都通过才提交。调用者不在世、已失去 `view|hid`、其生效声明/版本/安装过期或不完整，或任一程序/内建守卫拒绝，都以 `ConditionFailed` 给出提及 delegating caller 的具体原因并零设备动作；被拒的本地工具动作在其 tool round 上发 `effect.rejected`（`delegated: true`，reason 同直接路径带最终守卫的具体拒绝）。直接动作与 `any`/`track` 最终动作使用同一套 `Action` 守卫与 adapter 前串行段。

内核 `Kernel::install_declared_guards` 接收每个方法的完整声明列表。缺少安装、声明列表与当前生效配置不符、配置版本已变但宿主尚未刷新、或来源权限位不再是安装时的快照，均在适配器调用前以 `ConditionFailed` 拒绝；具体原因由 `Kernel::guard_refusal(stream, id)` 读取，模型拒绝事件写入 `effect.rejected.reason`。声明式程序守卫只能使用 `Body::Guard` 的同步本地 Rust 入口，引用必须严格为 `P<十进制修订号>.<函数>`（大写 `P`、非空十进制修订号、一个点、合法函数名；不接受 `17.allow`、`P.allow`、多个点、负数/溢出或路径字符；这统一了 CONTRACT 中 `<程序>.<函数>` 占位符的规范编码）；程序缺失、函数不存在、错误引用、程序/入口权限不覆盖来源当前权限位、入口是线程/Host 体而非同步守卫、回调 panic 或返回 `GuardVerdict::TimedOut`，都明确拒绝。同步回调只读最终 `Action`，不能提交、改坐标或扩大范围。

内建 `target_visible: true` 要求当前场景已观测、前台且可见；坐标动作的点必须在可见视口内，对象动作要求候选快照属于当前 scene epoch（`CandidateSnapshot.scene.epoch == SceneState.epoch`）、成员 `visible` 且 bbox 中心在可见视口内，对象的 `Identity.generation` 是其自身对象代次，独立于 scene epoch，不得把两者互比；同时候选快照必须是可信的新鲜证据：`captured_us <= 当前宿主时间`，年龄不得超过 `device.scene_max_age_us`（非零时，且至多 2,000,000us）或默认上限 2,000,000us（2 秒），超龄/未来时间戳的候选快照拒绝。无法核验的窗口目标按拒绝处理。该判断仍是 Host 最后发布的候选快照，不是设备实时原子可见性。内建 `foreground_window: "unchanged"` 以该声明生效时首次观测到的场景代/epoch 为基线，要求之后的前台可见窗口未换；暂停/恢复与无关热编辑保留基线，守卫声明改变会重建基线。两种内建条件同时写出时也必须同时成立。

**可原子化窗口。** 最终守卫、排空资源队列和 `Kernel::dispatch_next` 的适配器提交处于同一段受信串行代码：动作在取得全部资源并经 `any`/`track` 解析成最终坐标后，守卫才运行；守卫通过时内核复查票据、撤权、截止时间并同步进入 `DeviceBridge::submit`。这消除了“验证后重新排队”的宿主内部窗口，但守不住外部世界：另一线程/设备仍可在回调读取快照之后改变窗口、焦点、页面或目标。适配器或设备的传输/执行队列若继续等待，跨进程 IPC 到真实动作生效之间还有不可原子化的时间窗；需要严格条件写的场景必须在适配器/设备端用版本比较或条件写入合并最后检查，否则保持禁用。回调必须短小、不阻塞、不 unwind；内核不抢占阻塞中的回调，`TimedOut` 是守卫自己的明确失败结论，而动作年龄到期仍记 `Stale`。

**不确定与断流。** `uncertain` 的回执按失败结算且永不重放；设备关闭时仍在途的请求按 `uncertain` 结算。

- 程序运行器在提交本地效果时登记持键和鼠标按钮的所属轮次。正常结束、失败或撤权时，宿主按该轮仍可能按住的输入发送 `release`。只释放一类时，另一类明确传空数组。急停仍请求全部释放。
- 设备报告窗口失去前台或变为不可见时，宿主会立即撤回尚未开始的按住请求，并按所属轮次释放旧目标上的持键和鼠标按钮。已开始的按住请求仍接收原回执，成功或结果不确定时按需补发释放。场景查询回复和主动事件遵循同一规则，同一批事件里的快速复焦也不会恢复旧的按住状态。仅改变视口大小或在同一前台窗口内导航时，宏仍可按计划显式松键。切换目标窗口的适配器应先报告原窗口失焦，单独更新 `epoch` 无法区分页面导航与窗口切换。轮次可以继续计算，后续操作照常接受当前场景检查。
- 程序轮和模型轮共用清理规则。两轮按住同一键或按钮时，最后一轮退出才自动抬起。另一轮还在等按下的回执时，宿主保留待办清理。如果设备拒绝按下，原轮的清理继续。如果撤权时动作已经开始，第一次释放可能早于实际按下。设备随后确认按下或报告结果不确定时，宿主会再检查并按需补发释放。每次请求分别记录回执，`input.released` 的 `requested` 是请求范围，`released` 只列设备确认实际抬起的项。

**紧急停止。** `DeviceBridge::estop` 依次：撤回未开始的 act（`cancel`）、发 `estop`、发一次全量 `release`。紧停后的新效果在桥里直接拒绝。

设备同一批消息内的急停覆盖整批采集回包，与消息顺序无关。变化监听器在解码和锚点回退前丢弃对应票据，记录 `change.frame_rejected`，原因为 `estopped`。预卷的成功回包按缺帧结算，`frame.missing` 的 `detail` 为 `estopped`，画面不会进入时间线。已派发动作的回执照常结算。

**退出回执。** `DeviceBridge::pending_releases()` 单独统计仍待设备确认的清理请求。轮次结束时这个数可能大于零。`Host::run` 返回前收取已经就绪的回执。嵌入方若要等候迟到的回执，可以在急停后继续有界调用 `step`。`shutdown` 最后收取一次就绪消息，对仍未确认的每张票记录一条 `input.release_failed`。迟到回执不会改写终态。

`hr-host` 正常退出时也按票跟踪全量释放，事件的 `purpose` 为 `shutdown`。等待最长一秒，设备拒绝或未及时确认时摘要为 `drained=false`。急停时 `purpose` 为 `estop`，清理和在途效果共用两秒的回执等待时间。单轮释放仍保留原轮次和独立票号。

## 5. 程序轮

运行器在每次宿主循环中先取任务，再处理运行中程序的调用、信号和结束消息。如果取任务后有新程序入队，或者已有排队任务的程序释放了并发名额，宿主会在仍有任务等待时唤醒下一轮循环。下一轮仍由内核按原顺序检查权限和并发条件。单纯等待独占入口或并发名额不会持续唤醒宿主。

程序轮与模型轮由同一个调度器产生（I2、I3）。宿主把 `Turn` 交给内核的程序队列（`enqueue_program`），运行器自己出队（`next_program`）、执行、回复并把 `Turn` 以 `finish` 或 `fail` 交回。函数级权限与并发全部由内核执行：入口的 `Access`（`Exclusive` / `Concurrent(n)`）、队列策略（`latest` / `ordered` / `parallel` / `exclusive`）与调用授权（`set_call_grant`）。`ordered` 只串行同一个 Trigger 自己的事件；`exclusive` 让该轮次独占整个程序实例：它只在程序空闲且排在自己的队首时运行，运行期间任何其他 Trigger 的任何入口都不能出队，后来的轮次也排在它后面。

模型的 `program` 工具与宏的 `program` 步骤按程序编号和函数名查找接收调用的 Trigger。宿主只考虑能按句柄接收信号、且绑定版本有效的入口。命名广播订阅不能代收调用。模型省略 `function` 时，必须只有一个这样的入口。多个 Trigger 绑定同一函数也会导致歧义，调用者可改用已获授权的具体 Trigger 路由。缺失、歧义、权限不足或准入失败均不尝试其他函数。实际进入队列的函数可在 `program.enqueued` 和 `program.started` 中核对。

**调用授权的范围。** 工具绑定、模型的定向调用、宏的程序步骤和定向信号只授权本次投递。宿主每次重新检查对应的路由或步骤权限。成功或拒绝后，调用者都不能据此直接调用该函数或向它广播。直接调用具名入口仍需受信宿主授予 `set_call_grant(..., true)`。在当前进程内，同一调用者代次对同一入口的在途子轮共用撤销令牌，显式 `set_call_grant(..., false)` 也会阻断宿主经路由发起的新调用，直至显式重授。重授不会恢复旧回执，已派发的设备效果仍按实际回执结算。

`ProgramRunner` 有两种实现：

| 运行器 | 说明 |
|---|---|
| `InProcRunner` | 进程内可信程序。每个调用独占一条常驻池的长线程（见下），线程与宿主之间只有两条通道：请求（效果、信号、调用、回复、文本、续订、读帧、结束）与响应。它从不阻塞宿主线程。 |
| `ManagedRunner`（`#[cfg(windows)]`） | 托管程序（`managed::Deployer`）。部署器自己持有 `Turn`：`next` 出队并发给工作进程。**`ManagedRunner::poll` 只出队、不再 `pump`**：报告由拥有部署器的一方每步泵一次并自己结算（`hr-host` 的 `ManagedHost` 就是这样做的），同一步内完成的调用不会被别人取走。部署器按出队轮次的配置快照检查独占绑定，在复制 ROI 句柄和发送请求前完成。相同所有者可重复调用。绑定失败时按程序和队列事件定位原轮次，发 `ProgramCancelled` 和 `RoundAborted`，不分配调用号，也不发 `ProgramStarted`。 |

**线程体跑在常驻池上。** `InProcRunner` 在 `Host::new` 时建一个 `kernel/src/pool.rs` 的 `Pool`（契约见 `docs/POOL.md`），程序体走长道 `spawn_long`：一条长线程在第一次需要时创建，之后常驻，调用之间复用；一个运行中的调用仍然独占一条线程，语义与“每个调用一条新线程”相同，只是线程不再随调用创建与销毁。池的上限是 `programs.pool_long_workers`（默认 64），达到上限时提交被拒，轮次以 `no program thread: …` 明确失败并把 `Turn` 交回内核（`kernel.fail`）——不排队重试。`advance()` 每步 `poll` 一次票，四种终态（`Finished` / `Panicked` / `Cancelled` / 票已退休）都算“线程体已离开”：`Panicked` 的调用按失败结束轮次，`Cancelled`（排队中被取消、从未运行）按取消结束，都不会留在 `running` 里。池令牌跟随轮次的取消；超时与 `cancel_all` 显式置位。宿主销毁时 `pool.cancel_all()` 后 `pool.shutdown()`（有界等待，不理令牌的任务体被留下并报告）。`Host::program_pool_metrics()` 给出池的计数。

宿主查询到仍在排队或运行的任务时，会在同一把锁下登记一次完成通知。工作池记录返回、异常或排队取消后唤醒宿主，即使程序没有发出 `Finish` 也能结算。先收到 `Finish` 时仍需取走工作池的最终结果。取消宽限期结束后，只有仍在运行的任务会被分离。宿主放弃其结果，工作线程继续占用池内名额，直到任务实际退出。

`ProgramCtx` 给程序提供：

- `is_grace()` 读取内核的确认轮标记。显式续订模式下静默后安排的确认轮和声明了 `lifecycle.grace` 的确认实例都会返回真。普通调用参数中的同名字段不影响该标记。宿主也只在确认轮的 `round.started` 事件中加入 `"grace": true`。需要避免重做的程序应在执行动作前检查标记，例如用 `if ctx.is_grace() { return Ok(()); }` 跳过已完成的工作。是否续订仍由内核根据本轮决定和权限裁定。
- `submit` / `act` / `wait_effect` 提交效果（`program_effect`）并等回执。已入队的动作若在下发前因过期、撤权、取消、守卫失败或跳过而终止，宿主按原轮次和 `effect_id` 发出一次 `effect.rejected`，账本不会把守卫拒绝记为设备结果不确定。已经下发的动作保留设备实际回执。
- 进程内程序可用 `act_receipt(action)` 或 `submit(action)` 后的 `wait_effect_receipt(ticket)` 获取 `EffectReceipt`。每张票的回执只能消费一次，`wait_effect` 与 `wait_effect_receipt` 二选一，复制票据不会产生新回执。`status` 与原有 `act` / `wait_effect` 返回的内核状态一致。`device` 的类型为 `Option<checkpoint::DeviceOutcome>`，已下发时给出 `Applied`、`Rejected` 或 `Uncertain`。拒绝与未确认都可能对应 `Status::Failed`。已下发的 `act` 即使收到同票号的通用错误或其他类型的回复，也只能记为 `Uncertain`。这表示动作可能已产生效果，不可当作确定拒绝重放。下发前终止或仅由宿主执行的输出返回 `device: None`。提交未获受理、等待被取消或超时仍返回 `ProgramError`。
- 票据仅在发起调用的进程内程序轮有效。`Ticket::id()` 是轮内序号，不能用来跨轮查询。可按不同顺序等待多个票据，每份回执只消费一次。跨宿主、跨轮或混用调用票与效果票时，等待操作返回 `ProgramError::Refused`。托管程序协议保持不变。
- 场景身份变化时，仍在等待派发的程序输入会过期。程序成功读取 `change_frame()`、`latest_frame()`、`frame_roi()` 或 `pin_frame()` 后，本轮后续输入也受该场景约束与读取时的捕获时间/年龄截止约束。仅有 DOM 修订不会切换场景。**读帧污染本轮全部出站副作用：** 一旦本轮成功取得帧证据，普通 `call` 与普通 `signal` 也必须通过同一证据硬门（绝对 deadline、最早 generation、已观察的变更样本代次）；这项约束覆盖所有 Target 类型，不因发送轮当前是 Program、Function、Kernel、Macro 还是 LLM 而失效。绝不能因为换了出站种类、经 Macro/LLM 中继、另发一帧或新读到当前帧而解除或上调。证据仍 live 时，继承的最小值穿过这些中继继续约束最终 Program/Kernel builtin；LLM 模型轮自己的图像证据与继承值取最小值后同时写入 RoundState、Turn 和后续 intent 使用的 `caller_twin`，不能覆盖继承值，也不能在自身图像更早到期后借继承值继续中继。过期的模型 `macro` / `define` / `publish` intent 在创建调用或发布前即以 `stale_frame_evidence` 拒绝。Macro 的 effect step 也先对新的实体设备动作过同一证据门；**Output-only（`speak` / `display` / `announce` / `capture`）与显式 `key_up` / `button_up` 清理豁免这道新证据拒绝**，保持既有 ticket、权限、scope、时间、kernel 与回执检查并按原语义结算（否则旧场景里已按下的键可能永远无法显式抬起）。该豁免不是给新物理动作放行；其它实体 Macro effect 仍拒绝。场景 generation 移动时，已经排队、目标为 Macro/LLM 但携带继承 generation 的本地 effect 轮同样在派发前过期（Output/释放清理沿用既有豁免）。**普通 LLM 模型流不是本地 effect 轮：** 它自己的开放 stream round 若携带继承 generation，场景移动会让其中仍在 Waiting 的实体设备调用逐 call 过期（之后入队的实体调用同样受约束；Output-only 与显式释放除外），但不改写该流的绝对 deadline、开放状态或已经 Running/Success 的回执。过期后新发出的普通实体 raw model effect（Functions / Compact / Symbols）：若 `caller_twin` 携带的已记录或继承 evidence generation 为 `Some(g)` 且 `g != host.scene().generation`，则在 `effect_intent` 做权限检查、依赖 parking 或 kernel 入队之前即以 `stale_frame_evidence` 拒绝（不发 `effect.queued`）；若该 generation 为 `None` 或等于当前 `scene.generation`，仅时间 deadline 到期并不触发这道顶层早退。其中通过其它普通检查（如 allowed_action、max_actions、依赖、转换/编码）而实际被 kernel/Tools 入队的普通 raw effect 产生 `effect.queued`，并在 kernel reserve/final dispatch 校验 `now >= deadline` 时判 `Stale`、发出 `effect.rejected`（reason 为 `stale before dispatch: the effect missed its freshness window`），保留该 round 的 `stale_actions`、timeline 与 ledger 统计，绝不 dispatch 或 act；其它前置拒绝（动作不允许或达到上限等）、依赖 parking、取消或既有结算路径仍可先决定效果，不能把本段理解为所有时间过期 raw 都必然 queued/Stale。带 selector 的调用（`Any` / `Track`）仍经 `with_turn` → `tool_effect` → `start_call` 的完整 live 帧证据门，时间或代次过期均在创建调用前即拒；模型 `macro` / `define` / `publish` intent 不走 `start_call`，而由 `macro_host::handle_intent` 自己的 live-evidence 门在创建调用或发布前以 `stale_frame_evidence` 拒绝。Output-only 与显式 `key_up` 释放仍沿用各自原有检查，不因这道新门改判。Macro 的 model step 在启动外部推理前复核继承证据；已排队但尚未获配额发送的 pending model step 也在真正启动前复核。已经发出的推理不回滚，且 Macro model step 只把文本返回 runner，模型 tool events 不执行，后续程序/信号/设备 step 仍逐项复核。Effect 仍以既有 `Stale` 结算并保留真实设备回执；没有帧证据、只是 validity 到期的 LLM/Macro 出站路径不进入该门。显示、语音、采集和显式释放按键或鼠标按钮沿用各自的检查；Macro effect 与模型 effect 的新证据门都不得将这些清理改判为 `stale_frame_evidence`。
- `signal(name, payload)` 同步返回本次实际启动的子轮数。内核检查发送轮仍可执行、具备 `RUN` 和 `SIGNAL`、负载不超限且发送轮深度小于 16。每一跳保留直接发送者与负载，深度加一。部分订阅者忙时，其他订阅者仍可启动。未获准的投递不会排队重试，也不会覆盖同一订阅者正在等待的宿主广播。带帧证据且已不 live 的程序轮在查找订阅者（含 Kernel builtin 目标）之前即被宿主拒绝：`signal` 返回 `delivered = 0`，发出 `intent.refused`（稳定 `reason = "stale_frame_evidence"`、`op = "signal"`，只带调用序号），不产生 child、round 或设备意图，审计不含广播名与 payload。
- 普通程序可订阅具名广播，`source.call_only=true` 的入口只接受按句柄调用。直接以设备内核函数为目标的订阅会把参数当作设备操作，因此发送者还须持有该函数要求的设备权限和 `set_call_grant` 授权。升级前若依赖程序广播触发这类函数，请逐个核对授权。订阅本身不会给发送者增加权限。
- 进程内程序用 `sender()` 读取内核随调用或信号负载记录的直接发送者，用 `expects_reply()` 判断本轮是否有回复通道。宿主广播的发送者为 `None`。即使负载中的字段声称自己有某个身份或回复通道，也只作为 `args()` 数据处理。发送者身份不授予权限。
- `call` / `wait_call` / `call_and_wait` 调用另一个入口并等回复。进程内程序的首次 `reply` 通过权限检查后即可交付，显式的 JSON `null` 也是有效值。程序若在回复前失败或直接返回，程序调用方得到 `ProgramError::Refused`，模型调用方收到错误回执，依赖该调用的 `after` 动作不会执行。旧版把程序失败当作成功的 `null`，依赖这一行为的程序应显式回复。回复通道交付或关闭时会唤醒宿主，关闭调用超时也能及时结算。带帧证据且已不 live 的程序轮发出的普通 `call`（以及帧委托）在选定目标、创建 child 或入队前被拒绝：worker 收到 `CallFailed`，稳定 reason 为 `stale_frame_evidence`；宿主发出同 reason 的 `intent.refused`（`op` 为 `call` / `call_with_frame` / `forward_frame`），只含调用序号，不回显目标、参数或帧。没有 child、`round.started` 或 `effect.queued`。
- `latest_frame` / `frame_roi`：读宿主发布的最新帧（`FrameStore`，零拷贝 `Arc`）或按物理像素裁剪一次。每次读取都按当前注入时钟复核：回合仍可执行且持有 live `VIEW`，裁剪位于本轮声明的 capture feed 内，帧的 `scene`（epoch）等于当前场景；带发布 generation 的帧还须生成号等于当前 generation（未带 generation 的只有低层受信 `publish` 入口，仅供受信宿主/测试，身份移动时会被清空）。`now` 早于 `captured_us` 时拒绝；新鲜区间是半开区间 `now < captured_us + 有效上限`，`now` 恰好等于界限也返回 `None`。有效上限取本轮各声明 feed 的 `window.latest.max_age_ms` 与 `validity.max_age_ms` 的最小值；本轮没有任何 latest 声明时沿用契约默认 latest 窗口的 1000 ms（`LatestWindow::default`），不会无限期有效。
- `change_frame()` 供进程内程序读取触发本轮的[变化帧](CHANGE.md#reading-the-triggering-sample-in-a-local-program)。仅支持含 raw 的设备像素 latest 窗口，每次读取都检查当前权限、版本、场景、区域、时效和字节上限。样本失效或被回收时返回 `None`。观察器的样本不会替换全局最新帧。 `change_frame()` 沿用同一半开边界：`now - captured_us >= 上限` 即返回 `None`。
- `pin_frame(roi)` 固定本轮获准读取的一帧原始 RGBA，返回的 `FramePin` 仅在原调用轮可发起委托；它经过与 `latest_frame`/`frame_roi` 完全相同的年龄、场景与权限检查。宿主在看到 pin 请求时先验证原始 RGBA 可固定（非 encoded、geometry 尺寸一致、像素长度恰为 `w*h*4`）再提交证据；格式不满足时 `pin_frame` 返回 `None`，且不写入捕获时间、截止或 generation，后续动作不受限。成功 pin 在发放时绑定其签发 generation；`call_with_frame(to, args, &pin)` 检查当前 VIEW、DELEGATE_FRAME、SIGNAL、目标入口授权与接收方声明的范围，并要求本轮证据仍 live、pin 的 epoch 与签发 generation 都等于当前场景，随后走普通调用队列，用 `wait_call` 取回复。JSON 里写帧编号不能获得授权；本轮后来在 G2 成功 fresh read 也不能把 G1 pin 重新签成可用。
- `received_frame()` 只读本次委托，不授予最新帧的读取权。`forward_frame(to, args, roi)` 要求 DELEGATE_FRAME 和 SIGNAL，可缩小区域，不能扩大；每次读取/转交都复核本轮证据的绝对截止与最早签发 generation。证据截止已过或 round 曾在旧 generation 持有证据时，读取返回 `None`、转交被拒，即使本轮随后在 G2 成功做过一次 fresh read 也是如此。转交会消耗收到的引用，后续准入失败也不会重放。上游撤权会阻止后续读取和执行，已经交给受信代码的字节无法收回。
- 一次成功的最新帧读取（含裁剪与 `pin_frame`）把该帧的 `captured_us` 与本轮有效年龄上限写入本轮证据：后续 `submit` / `act` 继承硬截止，到点得到 `Stale`，派发只向适配器下发剩余 TTL。本轮再次成功读取只取更早的捕获时间、截止与签发 generation（`min`），不能刷新已经入队或先前动作的截止，也绝不把 generation 上调：曾在 G1 持有证据的轮次在 URL-only 或 epoch move 后仍可通过 latest 读取获得 G2 像素，但本轮保留 G1 记录，后续动作仍为 `Stale`，旧 pin/委托资源仍被拒，新 pin 也不能在该轮重新委托。未读或失败读取不添加限制；`pin_frame` 的格式验证在宿主提交证据前完成，失败返回 `None` 且不绑定任何限制。托管进程由 `roi_inputs` 自动采用的 ROI 输入走同一个证据规则：成功 attach 后，采用的最早捕获锚点、证据截止与签发 generation 也逐字段取 `min` 回写到该轮宿主 `RoundState`（generation 0 是真实值，失败 attach 不写回）；因此 `action_deadline_us()`、`next_wake_us()` 与到点后的本地 `Stale` 结算看到同一硬截止，已入队动作无需外部事件即可按时收到拒绝回执。`Turn` 仍是最终动作闸；已经由托管 runner 从宿主轮表接管的 `RoundState` 由该 runner 保存并接收同一更新。所有携带帧证据的父轮都传播同一证据，不只帧委托：到期前，任何携带继承证据的轮（含 Macro step 与模型 tool call）发出的普通 `call` 和 `signal`，其每个 Program/Function/Kernel builtin 子轮都在 `dispatch_turn` 开始前继承最早证据锚点、绝对 action deadline 与签发 generation；Macro 的 program/signal/effect/model step 与模型出站 intent 也先按宿主当前场景复核继承证据；模型管理 Macro 的 intent 使用组装合并后刷新的证据镜像。子轮或 Macro/LLM 轮再调用或广播时继续以 `min` 传给孙辈，绝不取较晚值、上调或解除；已不 live 的中继在创建最终子轮或效果前被拒绝。新加的帧证据专属门只在 `has_frame_evidence()` 为真时生效：仅有 validity、未读帧的模型/Macro 普通调用、广播与效果不被误标为 `stale_frame_evidence`。action deadline 是证据截止与 validity（锚定 `min(opportunity_us, evidence_us)`）的较早者，`call_inner` 在 `now >= deadline` 时拒绝，子轮不能超出父轮的 validity 或旧帧 TTL。没有帧证据的普通 periodic RPC、程序调用和模型路径不进入污染门、不被新加限制。`received_frame()` / `received_tiles()` 在截止已过或场景移动后返回 `None`；子轮也不能借转交延长旧帧的 TTL。
- 同一发布帧的相同裁剪由宿主复用，最多保留 64 项、合计 64 MiB，超出时独立裁剪。换帧或清空即丢弃缓存。这条调用路径仅支持 `Body::Thread`，不向托管进程或模型传递原始帧。
- 对包含或交叠区域，可预先用 `RoiPlan::new(&regions)` 规划最多 16 个物理矩形，再用 `received_tiles(Arc::clone(&plan))` 读取当前获授区域。计划只描述几何关系，必须包含当前获授矩形，返回值仅含该矩形内的紧密 RGBA 图块。用各块的 `geometry` 定位。规划超过 16 块时回退到各自的精确矩形。
- 进程内运行器另外缓存委托帧的裁剪，按同一源对象和精确矩形复用，最多 64 项、64 MiB。超过缓存上限仍按原权限单独裁剪。发布下一帧不会改变已固定的帧，缓存通过弱引用识别旧源，下次裁剪时淘汰失效项。普通读取和图块读取每次都重新校验委托。缓存命中不授予新权限。
- `cancelled` / `cancellation`：轮询取消标志；
- `text`、`renew`、`reply`、`args`、`event`、`source`。

**程序轮的输出边界**随触发时的配置生效。热改从下一轮开始，同一 Trigger 的并发调用分别计数。

- `ProgramCtx::renew()` 每轮最多提出一次续订请求。`output.lifecycle` 非空时必须含有 `renew`，否则宿主记录 `intent.refused`，程序结束消息也不能重新提出该请求。内核在轮次结束时检查实时续订权限。自动续期和静默宽限仍遵循 Trigger 的生命周期配置。
- `output.actions` 非空时，程序提交的中间效果和最终内核动作都要列在其中。可用内核入口名，也可用 `dblclick` 表示 `dbl_click`、`fill` 表示 `type` 或 `fill_at`、`scroll` 表示滚动或坐标滚动、`key_down` 表示 `hold_key`。声明不会增加权限，派发时仍检查实时授权。
- `output.max_actions` 默认每轮 128 个。每次入队扣一次，失败、取消或读取回执都不退还。未受理的请求不扣额度。长驻程序若要提交更多动作，应显式设置所需上限。旧式无配置槽位沿用原行为。
- `submit` 和 `act` 在入队前遭拒时返回 `ProgramError::Refused`，宿主记录 `intent.refused`，不计作设备结算。直接以被禁止的内核动作为目标时，轮次中止并说明 `output.actions` 限制。
- `output.free_text=false` 时，宿主丢弃 `ProgramCtx::text` 片段。调用正常结束后，获准读取该程序的输入块显示 `empty`，不会沿用上次调用的文本。失败时输入块仅显示 `failed: details withheld`，宿主的轮次中止事件保留原始错误。结构化 `reply` 仍按调用协议返回。

`program:<id>.<function>` 输入块按宿主接纳轮次的顺序更新。同一入口的新轮一旦发布文本、空结果或失败，旧轮迟到的片段和结束消息都不能覆盖结果或重置 `max_age_ms`。宿主最多缓存 32 个入口，按最近更新时间淘汰最旧结果。淘汰后仍在运行的旧轮不能恢复该结果，后续新轮可以正常发布。

每个入口的正文或错误详情最多保留 4096 字节的完整 UTF-8 前缀，截断会附带提示。其他 Trigger 读取正文、错误及其更新时间需要对当前结果的生产者有 `read` 权限。只有宿主清除内容后留下的停止标记可以在撤权后显示。

进程内程序被取消或超时后，宿主立即撤下未完成的文本，无需等工作线程退出。程序异常退出、未能提交结束消息时也会清除原有结果。获准读取的输入块显示 `failed: details withheld`，原始异常信息保留在宿主诊断中。迟到的结束消息不能恢复这段文本，更新轮次已发布的结果不会受影响。

**持续运行**：一次性 Trigger 触发的程序保持在途，反复产生效果与信号，直到它返回、RUN 被撤、到期或被取消。取消一个调用者只取消它自己的轮次（内核的取消令牌按槽位隔离）。`target.exclusive_instance` 的轮次在撤权后由宿主确认结束：进程内程序是协作式取消，宿主在程序返回后发 `program.finished {status:"cancelled", confirmed:true, exclusive:true}`（线程不可强抢占，超时不返回时另报 `confirmed:false, detached:true` 与 `limitation`）；托管的独占实例由操作系统 Job 强停，`program.finished` 的 `report` 给出 `Terminated { exit_code: Some(..) }`。独占绑定只要求该版本仅绑定这一个 Trigger（来源可以是 once、periodic 或事件驱动）：撤 RUN 取消的所有调用都属于它；若版本仍被其他 Trigger 共享，`bind_exclusive` 拒绝绑定，共享工作进程不会为某一个调用者终止。`hr-host` 的 `ManagedHost` 在仍有在途调用、构建中或正在停止/排空的版本时继续每个 `MANAGED_POLL_US` 泵一次部署器，因此退出确认不会因为轮次已经结束而丢失；部署器的看门狗与宿主期限同取 `programs.call_timeout_ms`。

**Kernel Program 目标走同一条队列。** `Target::Kernel(b)` 的轮次先 `enqueue_program` 进内核程序队列，由运行器 `next_program(KERNEL_ID, now)` 出队后才 `invoke_kernel`（内核的 `can_execute` 要求轮次已出队）。终结后 `collect_result`。

**超时与背压**：队列满时 `enqueue_program` 把原调用退回宿主，宿主按 `programs.retry_us` 重试，间隔随尝试次数翻倍（1、2、4…倍），连续 8 次仍满则显式失败该轮次；`programs.call_timeout_ms` 是程序等待回复与调用期限的上限（0 表示程序侧等 5 秒、宿主侧不设期限）。

**没有运行器的程序**不会派发：内核在注册时就拒绝把 Trigger 绑到宿主跑不了的修订（`ProgramNotInstalled`），已入队的也会被排空并结束轮次。

**所有入口都用真实准入。** 程序发的信号、程序调用、工具调用都把 `host.model_configured()` 作为准入闭包交给内核：没有配置模型时 LLM 目标不发射。启用准入限制时，`Kernel::admission_charges()` 返回 `(累计记账次数, 累计拒绝次数)`，`Kernel::admission_inflight()` 返回当前占用的模型并发槽数。

**接管轮次的运行器要清掉宿主的排队条目。** 运行器接管一个程序轮次（托管部署器从出队起拥有 `Turn`）时调用 `Host::forget_queued_round` 与 `Host::forget_exclusive_pending`，否则紧停会为每个历史托管轮次各发一条 `program.cancelled`。

`hr-host` 的托管运行器先尝试出队，再结算工作进程的回执。前一轮交还许可时，同一来源的有序后继可能还在内核排队。运行器按程序、来源代次和队列事件核对后继，唤醒宿主重新尝试出队，仍由内核检查现行权限。

每个已接管的托管轮次都有一条带轮次和来源的 `program.finished` 或 `program.cancelled`，对应 `round.finished` 或 `round.aborted`。程序回执记录 `program`、`function` 和队列 `event`。已派发的调用在 `program.started` 和回执中使用相同的 `call`，未派发的取消没有调用号。无轮次的部署、进程和迟到回复报告单独保留。急停取消表示宿主已中止该轮，工作进程是否已退出要看部署器的退出报告。

## 6. 预卷

调度器用 `Kernel::next_pre_roll_us` 给出开始准备的时刻（`next_due_us − 最大预卷量`）。从那一刻起，宿主对每个带 `window.preroll_ms` + `fps` 的 `capture.feeds[i]`：

1. **计划**：按窗口的理论时刻（`deadline − k·step`，含 deadline）记录采集时刻；每个时刻在 `时刻 − min(lead_us, 半个帧周期)` 发出一次 `capture` 请求（`preroll.lead_us` 默认 50 ms；提前量不超过半个帧周期，回执才不会落到该时刻的取样范围之外）。计划时把该 Feed 的取样规格（ROI、scale、窗口、fps、formats、quality、detail、预算）连同配置版本一起快照下来；

有效提前量受半个帧周期限制。请用目标设备与工作负载验证实际到达时刻。

2. **入轴**：回执的帧进入 `media::Timeline`。`captured_us` 取适配器上报的真实取样时刻并夹到宿主时钟；几何取 `CaptureReply.geometry`（见下文“几何来自设备”）；
3. **取样**：窗口内全部时刻结算后**立即**用**计划时的快照**和准备期取样 `select_prepared` 取样，交给**编码线程池**（`hr-encode-*`，不在内核线程上编码），结果作为 `PreparedBlock` 按（Trigger、配置版本、触发期限、Feed）存放。期限那一刻由提前捕获、在半个帧周期内的帧服务（`docs/TIMELINE.md` 4.5）；容差内没有帧时该时刻仍报 `NotYet`。编码完成时编码池唤醒宿主，且宿主在 `step` 中、派发本轮之前只收集已完成的编码结果（`collect_finished`：不做 gc/capture/plan/submit）；
4. **交付**：发射时 `PreRoll::take(kernel, &BlockRequest, now, bus)` 取走匹配的块；没有匹配的块就现场取样，并在事件里报告缺帧。

缺帧、截断按 `media::timeline` 的规则报告，不补造。场景代际变化（`SceneState::generation`）或几何变化使已准备的块失效并发 `frame.dropped`。

**就绪存储。** 编码池线程在编码之后接着做 JPEG（`encode_jpeg` 以标准 4:2:0 布局、保留传入 quality 的量化表；`ENCODER_VERSION=2` 只是 `ReadyBlock.encoder_version` 来源元数据，不在 key 中，也不触发失效）与 Base64，把结果包成 `media::ready::ReadyBlock`；`finish` 在宿主线程上把它按完整隔离键放进 `ReadyStore`（容量取 `preroll.capacity_bytes`）。`deliver_prepared` 取到块后按 `preroll::key_of` 查存储：命中就直接用块里的 URL，宿主线程不再编码；未命中走 `image_url`。场景、配置版本、几何变化、撤权、过期与紧停各接一次 `invalidate`。契约与没接的项见 `docs/READY-BLOCKS.md` 7.8。

**上界是锚点。** 预卷块的锚点是触发期限：晚于期限才开始的采集不进这一块（取样以上界 `min(deadline, now)` 为界，宿主在提交前再逐帧核对一次 `captured_us ≤ deadline`）。处理见下文“迟到帧”。

**几何来自设备。** 帧的几何标签是设备报告的物理像素区域：`origin_dev` 是起点，图像宽高按 `scale` 换算成设备像素（`device`：一图像像素一设备像素；`css`：一图像像素 `dpr` 个设备像素）。宿主不再用“请求的 ROI 或视口”给帧贴标签。

- 宿主按自己发出的 CSS 矩形和适配器的取整规则（`origin_dev = round(x·k)`，`k` 为 `dpr` 或 1，见 `docs/COORDINATES.md` 第 2 节）算出这一帧应覆盖的物理像素区域；设备报告的区域与它起点、远端各至多差 1 个设备像素时，块按**报告的区域**取样和存放，`take` 也按这个容差匹配请求的几何；
- 设备报告的区域超出这个容差：帧仍按报告入轴，但永远不服务请求它的 Feed，并发 `frame.missing`（reason `the device reported a region outside the requested one`）；
- 设备报了几何、但宿主无法把它换算成区域（例如起点加宽度溢出）：帧按“几何未知”处理，并发 `frame.missing`（reason `the reported geometry is not usable`），不凭空造一个；
- 设备不报告几何：帧标为“几何未知”，放进该（Trigger、版本、Feed）自己的保留区域——没有任何 Feed 能点名这个区域，内核也就不会把它当成某个真实区域的帧。由这类帧组成的块 `geometry` 为 `None`；`take` 对带 `geometry` 的请求拒绝交付并发 `frame.missing`（reason `geometry unknown`），除非 `BlockRequest.allow_unknown_geometry` 为真。`geometry: None` 的请求不要求几何匹配，照常交付，调用方从 `block.geometry` 看到它是未知的。几何已知时，块还带设备报告的 `dpr` 与 `scale`。

**版本与内容一致。** `plan` 快照规格，`submit` 只用快照取样，不用提交时的当前配置：配置在计划与提交之间变化（改 ROI / fps / formats）时，块按旧规格产出并带旧版本。`finish` 再核对一次：读者仍有 VIEW、场景代际未变、快照仍是该版本的那一份、块内每一帧仍带着块的几何，任何一项不符就丢弃并发 `frame.dropped`（reason `view revoked` / `scene changed` / `version changed` / `geometry changed`）。`media_feed()` 遇到不认识的编码名返回 `UnknownEncoding`，不静默丢弃；这样的 Feed 不被计划，并发一次 `frame.missing`。

**迟到帧。** 采集在锚点之后才开始（`started_us` 夹到宿主时钟后 `> deadline`）时，该帧不进这一块：它按自己的时刻留在时间轴里给下一轮用；该时刻在块里报为缺失，reason 为 `LateCapture`（不是内核的 `Gap`）；发 `frame.missing`（reason `capture started after the deadline`，`remedy` 写明补救）；宿主为该时刻**再采集一次**（每个时刻至多一次），重采的回执同样迟到时不再重试，`remedy` 为 `kept for the next round`。Trigger 已停止发射、已撤 VIEW 或已被回收时不再重采，该时刻直接按迟到结算，并发 `frame.missing`（reason `the late instant was not captured again`）更正前一条事件。

**VIEW 检查。** 取样前与交付前各查一次 `Rights::VIEW`：被撤 VIEW 的 Trigger 不再被计划、不再发采集请求、不再提交编码，编码完成的结果直接丢弃；已准备的块 `take` 失败并发 `frame.missing`（reason `view revoked`），块保留到保留窗口结束。窗口中途撤 VIEW 时，还没请求的时刻直接结算，块到期限时发一条 `frame.missing`（reason `view revoked`）说明它为什么没有准备，而不是无声地等下去。

**交付给模型轮。** 调度器启动一个带期限的模型轮时，宿主按（Trigger、配置版本、期限、Feed）把该轮自己的块取出来放进轮次私有的 `RoundState::prepared`；模型轮的组装先读它，再读调用方手工暂存的 `Host::prepared_mut()`。别的 Trigger、别的配置版本、别的期限的块到不了这一轮。配方对采集 Feed 的编号带 `prompt::CAPTURE_FEED_ID_OFFSET`，宿主在配置编号与配方编号之间换算，事件与降级说明里写配置编号。

**帧是共享的。** 每帧到达时包成一个 `Arc<StoredFrame>`，时间轴存一份副本（它的 API 接收所有权），其余全部共享指针：程序读 `FrameStore`、编码任务读 `Vec<Arc<StoredFrame>>`，发布只在最新帧变化时发生一次。

**编码线程池常驻、按需预热创建。** 某未提交块的全部采集 ticket 已发出（只差最后回执）时启动池并等 worker 全部 ready（仍在 capture request step，不占 reply→prepared 延迟窗）；若首个 block 尚未提交即 estop/clear，丢弃未用暖池并回滚计数为0，一旦有提交即随宿主常驻（`preroll.encode_threads` 条常规 `hr-encode-*` 线程，外加一条独立的 `hr-encode-tiny-0` 专用 tiny lane；`pool_threads()` 仍报常规配置线程数，tiny lane 随池 join）。**tiny lane 不与任何 general/slow job 共享 FIFO**：即使 `encode_threads=1` 且大帧 raw+flow 正编码，tiny 64×48 也由 tiny lane 独立完成。tiny 分类用 checked 乘法/加法：`sum(frame width*height)` 与乘格式数任一 overflow 或超 `128*1024` 一律非 tiny，不 wrap/panic。

**Round117 普通尺寸同拍就绪有界等待。** 非 tiny 的普通尺寸（已验证 640×360 raw 与 1280×720 raw+flow）仍由 general worker 并行编码，不占用 tiny lane、不新增线程；tiny 旧路、线程数与持久池语义保持。若普通块在 fresh reply-driven 的提交时刻（`last_ingest_us == now`）被提交，且其 `deadline_us <= now` 已到期、同时 `Host` 有一个可启动的到期轮，则调度前的同刻就绪等待可短暂等待这些 ordinary reply-driven jobs：它们必须已在 general worker 上执行，等待有硬墙钟上限 `REPLY_READINESS_WALL_BUDGET = 250ms`。**等待不是忙转**：Host线程真正阻塞在既有 `StopHandle::wait(Some(remaining), seen)`（Windows high-resolution waitable/普通waitable或portable condvar，本地`DeadlineWait`不spin）；encoder worker的batch完成沿既有`EncodeBatch.finish → wake → StopHandle::wake`改变generation并释放Host，因此新完成结果立即被收集；Stop/voice-stop/manual wake同样立即唤醒。唤醒后重读generation、collect已出结果并重算剩余预算，不丢失通知。每轮检查 Stop/estop，若等待期间到达则由Host立即latch `estop("stop handle")`并走settle-only退出。`Host::set_preroll_reply_readiness_budget_us(us)` 可把预算调低或恢复，但不可超过250ms；0 表示不等。**依赖按Trigger筛选**：只有 `deadline_us <= now`、且其自己的 `trigger` 在 `Host::startable_due_handles(now)` 精确集合中的 ordinary reply-driven inflight keys 才计数/等待/abandon；同一瞬间存在另一个慢大Trigger的reply-driven job但该Trigger并非可启动due时，它不算fast due的依赖，不被等待、不会被fast due的预算放弃，继续异步。多个都可启动due Trigger各自真实依赖仍会等待（模型轮读取其配置的feed块）；相应feed/block key由trigger+deadline+feed绑定，跨Trigger无关key不会混入。`due_reply_inflight`/`abandon_readiness_wait`共用同一纯predicate `due_reply_dependency`；较早提交的大编码、非到期窗口、没有可启动到期轮、配置回放旧时间线帧均不等待；不等待设备/模型/网络。

**同刻回执在到期调度前完成。** `Host::step` 入口先 `poll_device` 收采集回执；若最后一张 ticket 在此时才 settled，紧接的调度前收集会调用幂等的 `PreRoll::submit_settled_blocks`，并在 scheduler 组装 due round 之前等待该刚回执窗口的编码：tiny 旧行为是把 tiny job 等到完成；Round117 对非 tiny 的普通尺寸 reply-driven 作业在其 deadline 已到期且**其自身Trigger**位于可启动到期句柄集合时，也在同一 step 内进行至多250ms墙钟的真实阻塞有限等待（StopHandle notification，无忙转）；无关慢大Trigger的pending job不参与该等待，不延迟fast due。正常新鲜回执（独立测试实测640×360 raw约3.7ms、1280×720 raw+flow约15ms step墙钟，250ms预算留充分余量）因此先进入 `prepared`/正式 ready store，再被 due round 消费：`frame.selected` 先于 `round.assembled`，首轮 `media.complete=true, planned=filled=3, missing=0`，无需宿主回退编码；tiny 旧测试保持通过。若等待预算耗尽、被 Stop 打断或作业尚未完成，宿主**不**把局部选择当成 ready：立即放弃本轮等待，发显式 `frame.missing` 诊断（`readiness_outcome`=`bounded wall deadline expired` / `interrupted by stop`、`budget_us`、`remedy` 说明异步编码可服务后续轮），due round 按既有 `input assembly failed: NoObservation` fail-closed abort，绝不使用陈旧/替代帧，也不在宿主线程临时编码补图；该编码继续在 worker 异步完成，结果仍可进入 ready store 供后来新鲜轮使用，重复同刻步骤不会再次等待已放弃的 key。Stop 在等待期间到达会被立即 latch 并走 settle-only 退出，不必等到250ms预算。earlier/非到期普通大编码、没有可启动到期轮、pending capture/timeout 均不进入此等待；不提前 plan、发新 capture 或结算 pending/timeout；`captured_us > deadline` 仍按迟到/缺失 fail-closed，`VIEW`/场景/版本/几何/新鲜度校验不变。`frame.selected complete` 只表示取样位置已选满，不等同于块已经编码入 `prepared`：early submit 也会把 non-tiny 窗口交给异步编码并可能先发 `frame.selected complete`；必须同时看到正式 ready 命中/首轮媒体无缺且无宿主回退编码，不能把 selected 单独当作该轮有图。

**r5 计数与稳健边界。** 全局 `encode_threads_started()`/`encode_threads_joined()` 包含每条成功创建的常规 worker **及**唯一 `hr-encode-tiny-0` tiny lane；每池 started_delta == joined_delta == `encode_threads + 1`（测试线程串行下的 unit 直接断言）。`pool_threads()` 仍只报配置的常规线程数（旧“pool has configured threads”断言语义），`pool_joined_counter` 也只计常规线程；tiny lane 在 `Drop` 中单独 join 并计全局 joined，estop 前未提交暖池回滚/停止回收同样完整。边界：`tiny_jobs` 是单 tiny worker 的内存 FIFO（不设额外固定字节队列上限）；tiny 分类仅接收 `<=128*1024` pixel-format units 的块，tiny 专用 FIFO 与 general worker 隔离保留。Round117起 fresh-reply 同刻等待对 tiny_inflight 及 overdue reply-driven普通作业受硬墙钟 deadline约束（默认250ms；tiny通常远早完成）；Host阻塞在既有`StopHandle::wait`通知原语而非`spin_loop`/`yield_now`自旋，worker完成/Stop通知即时醒。普通作业依赖按精确startable due handles过滤，慢大无关Trigger未due的job不阻塞fast due、不被其abandon；若慢大Trigger自身可启动due则它是其自己的真实依赖，可能用完预算后failclosed。预算耗尽即标abandoned并继续异步编码，不再无界等不返回的worker（仍不声称worker panic自动恢复或重建）。慢/大普通编码在 general workers，不进入 tiny lane；普通尺寸正常新鲜回执在预算内由既有 warmed general workers完成，不新增线程/不改变 started/joined计数。没有可启动到期轮时不等待（tiny旧提交步骤测试语义保留）。每个编码块的每个请求格式是一个工作项：raw+flow 两个格式可分别由两条池线程并行，最后一个完成的格式按配置顺序合并结果并发回宿主；不按块另起线程，线程数与 `pool_threads()`/join 计数保持不变。一步里宿主把自己的预卷对象取出来再放回去（`drive` 与 `deliver_prepared` 里的 `mem::take`），但池不在其中：没有画面任务的宿主在任何一步都不创建、不回收编码线程，有任务的宿主只创建一次。线程只在宿主销毁时回收（`EncodePool` 的 `Drop` 关闭任务通道并 `join`）；紧停的 `PreRoll::clear()` 只清计划与数据，场景失效的 `invalidate` 只丢已准备的块，两者都不回收池——宿主线程不会在紧停里等一条正在编码的任务。编码结果交给宿主时，池唤醒宿主自己的停止句柄（P1-F 之前没有这条唤醒，块要等宿主下一次步进才被收集）。计数有两个口径：`host::preroll::encode_threads_started()` / `encode_threads_joined()` 是进程级，`PreRoll::pools_created()` / `pool_threads()` / `pool_joined()` 是单个宿主。

**持续采样与非预卷窗口（W4）。** 不是 `preroll_ms + fps` 的窗口（`latest`、`at_ms`、`range_ms`），以及条件、信号、外部事件驱动的 Trigger 的全部窗口（它们没有可预测的 `next_due_us`），由同一条时间轴上的持续采样流供帧：`plan_live_feed` 为每个（Trigger、配置版本、Feed）保留一个未决采集，速率取窗口自己的 `fps`（`range_ms`、`preroll_ms`），没有 fps 的 `latest` / `at_ms` 用 100 Hz（10 ms 一帧）。同一采样流同时至多一个采集在途；Trigger 停止、被移除、换代或失去 VIEW 后不再采样，也不留下唤醒。触发轮在交付时从时间轴取样：带期限的轮锚点是期限，事件轮锚点是触发时刻；`latest` 以交付时的 `now` 为上界，历史窗口以 `min(锚点, now)` 为上界。取不到时按时间轴原因报告（`NoFrame` / `TooOld` / `OutOfRetention` / `ViewportUnknown` / `NotYet` 等），授权不足报告 `view revoked`；没有预热、过旧、越界与撤权各自有独立原因，不冒充命中。非预卷窗口的块在交付时同步编码（没有更早的期限可供准备）；有期限的 `preroll_ms` 块仍走准备路径，准备块缺失时同样可从时间轴补采（按锚点上界，不混入锚点之后的帧）。

**采集失败与丢失回执。** `ResponseBody::Failed` 的采集回执把该时刻结算为缺失并把设备原因写进 `frame.missing`（`reason: capture failed`、`detail`），窗口内其余帧照常编码。超过期限 1 秒仍未到的回执按 `CaptureTimeout` 结算（持续采样流按采样时刻起算），并发出 `frame.missing`；一个丢失回执不会饿死整个窗口。两者都只影响该时刻，进入块的缺失原因分别是 `CaptureFailed` / `CaptureTimeout`。

**逐编码最小帧数。** 某个动态编码请求的帧数不足（`EncodeError::TooFewFrames`）只跳过该编码并发 `frame.dropped`（带格式名与原因，含 `TooFewFrames`）；同一 Feed 的其余编码（例如只需一帧的 `raw`）仍会产出。`PreparedBlock.image_formats` 与 `images` 一一对应，`formats` 仍是配置里请求的顺序；`skipped_formats` 列出被跳过的格式与原因。就绪存储拒绝超容量块时发 `frame.dropped`，写明 `needed_bytes` 与 `capacity_bytes`，块仍按原路径交付（宿主线程回退编码）。

**每轮媒体对账。** 每个模型轮的 `round.assembled` 事件带 `media` 数组，每个采集 Feed 一项：`window`、`planned`（窗口理论位置数）、`filled`（拿到帧的位置数）、`unique`（不同帧数）、`complete`（全部位置有帧且未截断、无缺失）、`duplicates`（同一帧服务多个位置）、`missing`、`truncated`、`anchor_us`、`now_us`、`frame_ids`、`frame_times_us`、`frame_offsets_us`（相对锚点，微秒）、`newest_age_us` / `oldest_age_us`（交付时帧龄）、`ready_hits`（命中就绪存储的图像数）、`post_trigger_encodes`（触发后在宿主线程编码的图像数）、`skipped_formats`。有块不等于填满：1/3 帧记为 `planned=3, filled=1, complete=false`；没有块的轮仍按配置窗口报告 `planned` 与 `missing`。`frame.selected` 事件同时带 `planned` / `filled` / `unique` / `complete` / `duplicates` / `truncated`，用于逐轮审计。

**标注随图进入最终请求。** 每个 `PreparedImage` 带该编码图自己的 `annotations`（`kind` / `bbox` / `label` / `clickable`）。组装器（`host/assembly.rs`）在每张实际出现在后缀里的 `input_image` **紧后面**放一个 `input_text`：明确这是前一张图的标注元数据，不是界面文本；`clickable=false` 的箭头/框/角标/残影/拼图角标是叠加，不是可交互区域；只有 `clickable=true` 的 base 或 grid_cell 等才是真实图像区域；逐条列出 kind、clickable、bbox 与 label。该说明在预算估计中按普通 Text 计入；`max_images` / `max_bytes` / 视觉 token 裁剪、上下文降级都按“图 + 其说明”为一个整体移除，不留下孤立的标注说明；图没有出现在请求里（缺帧、未支持、被裁剪）时说明也不出现；其它块的相对次序不变。两个格式的编码字节完全相同（例如无箭头的 flow 与 raw）时，按 URL 在请求中的出现次序绑定到各自的 `PreparedImage`，不串用第一张图的标注。

**交互标记来自真实事件（W4.6）。** `glyph` 的 `request.events` 不再由宿主传空向量：预卷编码任务（`preroll.rs` 的 `submit` → `EncodeJob.events`，编码线程读取）与即时路径（`deliver_live` 的 `EncodeRequest.events`）都携带按读者过滤后的同一份交互事件。

- **点击与键盘（设备入口）**：`Host::poll_device` 收到适配器 `event{kind:user_input}` 后，在折叠场景之后按当前场景代际调用 `PreRoll::record_device_event`。只接受形状明确的输入：`pointerdown`/`click` 且 `button=0` 为左键点击（`Click`），`dblclick` 为双击，`pointermove`/`mousemove` 为移动，`pointerover`/`mouseover`/`hover` 为悬停，`keydown` 按键名为 `Key`，可选的 `text`/`input`/`type` 为 `Text`；右键/中键 `pointerdown`、`wheel` 与未知或畸形事件不记。文本与键名截到 64 个字符。键盘事件没有自己的坐标，角标锚定在该场景中最近一次指针事件的位置；本场景尚无指针时，只有帧确实包含视口原点才锚在 `(0,0)`。浏览器适配器已按 `event.isTrusted` 与自身输入计数过滤掉页面脚本和宿主代理输入。
- **语音（可信语音前端）**：`Host::deliver` 把一个 `External`/`ExternalChannel` 事件送给 `rpm_class=voice` 且通道匹配的 External 模型 Trigger 时，记下该时刻开始的语音活动段。Voice 记录按同场景、按时间规范化：任一进行中段（`until_us=None`）由同场景中 **`at_us` 严格大于该段起点 `t` 的最早 Voice 记录**闭合，闭合时刻等于该后续记录的 `at_us`（后续记录本身可是进行中或显式闭合）；显式闭合段（`Some(until)`）的结束时刻保持不变；同刻记录不互相闭合，不会产生零长或倒置的派生区间。记录可乱序到达：每次新增 Voice 记录后都重算同场景所有派生闭合，因此更早的后续事件可把先前的派生结束时刻提前，较晚到达的更早进行中段也会在其时间线上下一个已存在的语音事件处闭合，不会留下 stale `to now`。交互日志容量为 4096；容量淘汰也重算受影响场景：若被淘汰的最旧记录是 Voice（即使本次插入是 click/key/text 等非 Voice，或新 Voice 属于另一场景），其场景的保留派生闭合按剩余日志重算；若本次新增 Voice，也重算新 Voice 的场景。这样被淘汰的 Voice 边界不会被继续引用——仍有更晚保留 Voice 时闭于下一保留 Voice，否则回到 ongoing（`to now`）；显式闭段仍保持权威。语音前端也可调用 `Host::note_voice_activity(at_us, until_us)` 提供精确的 `[at, until)` 区间（`until_us=None` 表示进行中）；该入口只存在于可信 Rust 宿主 API，页面、模型流、SQL 与 Program 都不可达。
- **按权限、来源、时间与区域过滤**：只有仍持有 `Rights::VIEW` 的读者能得到事件；日志按观察时的场景代际隔离，切场景清旧代事件；`submit` 在编码前、`finish` 在交付前各查一次 VIEW，撤权丢弃整个块。带坐标的事件必须落在该 Feed 帧的设备报告几何内（`FrameGeometry::image_geometry` 的 `contains_viewport`），再经 `ImageGeometry::from_viewport` 换算为这张图的图像像素；落在 ROI 外的事件直接丢弃，不夹到边缘，也不出现在标注里。设备未报告几何时带坐标事件一律不进该块，语音段（无坐标）仍可用。`glyph` 自身的时间窗（相对最后一帧 `captured_us`，默认 1 s）与五类可见性开关继续过滤：窗外、晚于帧时刻、全在画外的事件不画也不标注。
- **标注与缓存**：每个实际画出的图元带 `glyph_*` 标注、映射后的图像像素坐标、相对最后一帧的时间与 `clickable=false`，`base` 保持 `clickable=true`；它们随图进入最终请求的 annotation 文本。`PreRoll` 的日志有界（最多 4096 条，过期随 retention 回收），`PreRoll::clear` 清空。就绪块的键含 `ReadyKey.interaction = interaction_fingerprint(events, last_frame_captured_us)`：只对编码器可见时间窗内的事件取指纹（空可见集为 0），窗外旧/未来事件不参与；仅 glyph 格式取事件指纹，其它格式为 0。因此同一帧集合的有事件与无事件 glyph 不会共享 URL，窗外事件也不会造成无谓的缓存 miss。

**停止时的在途工作。** 紧停事件 `estop` 的 `data.media_inflight` 报告停止瞬间仍在途的媒体工作数：尚未收到回执的 capture 请求 + 已交给编码池但还没收回结果的块（`PreRoll::inflight()`）；已准备好的块与在途工作分开计，随后 `PreRoll::clear()` 清空计划与存储。

**等待资格按编码尝试归属。** view token 更换会 purge 该 view 的旧计划；同一 `BlockKey` 被新提交复用时，新尝试清除旧的 `tiny_inflight`/`reply_inflight`/`readiness_abandoned` 标记并重新获得有界等待资格。旧 `EncodeResult` 只清理自己 snapshot 拥有的 tracking，不能清除或改写新尝试的等待标记，也不计入新尝试的 `inflight`。

**编码池拒绝提交。** 若池的 worker 接收端已关闭（例如线程创建失败导致该 lane 没有 worker），提交不会被保留为幽灵 inflight：`submitted`/`inflight`/owner 与等待标记回滚，该块标为 skipped 并且不再重复提交，同时发出一次 `FrameDropped`（`reason="encoder pool unavailable"`）。`skipped` 随保留窗口 gc 和 view purge 清理。

**清理。** 期限已过保留窗口的采集时刻、已提交的块、已准备的块都会在每步回收；Trigger 停止发射（`next_due_us` 为空）后不再为它采集；紧停时 `PreRoll::clear()` 清空全部计划。

`input.blocks[i].preroll_ms` 只决定准备开始的时刻（内核的 `next_pre_roll_us` 已取最大值），采集网格由 Feed 自己的窗口决定。

## 7. 工具程序与工具 Trigger

模型轮的两个意图（`Any`、`Track`）只能由程序轮的 `Turn` 发起，所以宿主内置两个进程内可信程序：

| 程序 | 函数 | 内核入口 | 信号名 |
|---|---|---|---|
| `any_click`（id `1<<62`） | `click` | `Kernel::program_any_click_dynamic` | `any` |
| `track_click`（id `1<<61`） | `click` | `Kernel::program_track_click` | `track` |

它们各自绑定一个信号型工具 Trigger（Ring `System`、权限位 `Rights::ALL`、`renew_mode=auto`，占用内核的最后两个槽位，可由 `HostConfig.tools` 改）。宿主在 `Host::new` 里注册并 `bind_tool_handle("any", h)` / `("track", h)`；`Host::tool_handle(name)` 取回句柄。

宿主新建的 `any` 与 `track` 工具 Trigger 使用 `source.signal.name="*"` 和 `source.call_only=true`。调用方通过 `tool_handle` 寻址，内核在匹配具名广播时就跳过这两个工具，因此广播不会消耗工具的触发次数、留下待重试事件或增加发送者的送达计数。普通通配订阅仍能接收广播。对于已绑定的旧工具配置，`dispatch_turn` 仍会拒绝没有回复通道的轮次。工具程序还会核实调用者是模型轮次（`kernel.target(caller) == Target::Llm`）。

调用方式（模型轮或测试都走这一条）：

```rust
let (round, reply) = host.signal_tool("any", &caller_turn, payload, now)?;
```

`signal_tool` 检查工具绑定和调用者的 `signal` 位，再由内核检查入口撤权和本次准入。负载只随获准的工具轮送达。设备桥派发动作后，宿主通过 `collect_result` 收取终态，并按回执调用 `TargetSet::receipt`（任务键去重与确认后消费）。工具程序从 `Turn::sender()` 取得内核认证的调用者，缺少发送者或发送者缺 `view` / `hid` 都会被拒绝。负载里自称的身份从不采信。

`Turn::sender()` 的语义（读 `signals.rs` 与 `triggers.rs`）：`Kernel::call` 与带调用者的 `signal_with` / `signal_named_with` 会给子轮装上 `Message { from: caller.source, … }`，所以这些轮次有认证过的发送者；宿主广播（`Kernel::deliver`）产生的轮次没有 `Message`，`sender()` 为 `None`。`from` 由内核从调用者的句柄写入，负载只是不透明的 JSON，伪造字段不会被读取。工具程序据此：有发送者才授权，没有就拒绝；宿主自己用回复通道（`Turn::expects_reply`）区分调用与信号。

负载约定：

| 信号 | 负载 | 说明 |
|---|---|---|
| `any` | `{"task":"<任务键>","scope":0,"count":1,"selector":{"ids":…,"kind":…,"label":…}}` | 任务键是宿主拥有的字符串，哈希成 `TaskKey`；`count` 必须恰为 1（一次调用点一个成员，多选未交付）；`selector` 可选，只允许 `ids`/`kind`/`label`，各条件取交集 |
| `track` | `{"track":"<追踪引用名>"}` | 追踪引用由 `Host::tools_mut().bind_track(name, TrackRef)` 绑定，且必须属于 `track` 工具 Trigger。模型 Functions 输出 `{"name":"<绑定名>"}`（扁平别名 `{"track":"<绑定名>"}`）原样传入该名，例如配置 `tools.vision.tracks[].name="go"` 的绑定由 `track` 工具 `{"name":"go"}` 寻址；旧的数字对象形式 `{"id":n,"method"?:m}` 继续拼 `object:<id>:<method>`（见 PROTOCOLS）。`name` 不得与 `id`/`method` 混用；它必须去空白后非空、不含控制字符、至多 8192 字节（parser 与 `tools.vision.tracks[].name` 的配置校验一致，存储不自动 trim，模型须按配置的全名调用） |

**动态追踪算法（P04 / G-12）。** `track` 负载还可带 `{"algorithm":"<name>","version"?:v}`（与 `track` 引用并列，非模型坐标）；`track_body` 先核 caller `VIEW|HID|RUN` 与工具 Trigger `VIEW|HID|RUN`，再向宿主 `AlgorithmRegistry` 解析所选算法（缺省为 `tracking.default`），最后才查找/懒创建绑定。未知名称、未声明版本、大小写错、禁用、无可信工厂或混合字段在候选查询/设备提交前拒绝并发 `track.algorithm.rejected`；仅在 `program_track_click` 成功启动跟踪点击流后才发 `track.algorithm.selected` 并回执 `{"track":name,"algorithm":{"name":…,"version":…}}`（无 view pool/目标不可见时只 rejected，无虚假 selected）。旧数字 `{"id":n,"method":m}` 的 intents 负载固定携带 `algorithm=m.name` 与 `version=1`，同名 trusted_rust 更高版本不能覆盖旧 method；保留内置 id `last_position@1`/`constant_velocity@1` 不可声明/注册为 trusted_rust（`BuiltinConflict`），同名更高版本可 trusted_rust。当前 enabled/有工厂/调用者可见的算法名在每轮请求装配前动态写入 track schema 的 `algorithm.enum`；正在进行的旧轮保留自己的 catalog 快照（`PromptBook` recipe）。`ToolState` 以 `(bound name, algorithm name, version)` 保存独立 TrackRef；`vision_feed` producer 用 `tracking.default` 主动绑定 primary，并保存 host-private 最新帧/图标/身份/策略模板供显式选择其它算法时惰性创建新绑定，旧绑定不换算法。vision producer 把 chosen id 与 live token 写入 ActiveTrack 自己 `Tracker` 的内部 TrackRef；禁用/删除/重新启用让旧 token 永久失效，下一帧只移除该算法 active 并按死 token 清理对应 binding、恰发一次 `vision.track_lost state=AlgorithmRevoked`，不误伤其它算法；重新启用默认算法后 producer 用新 token 主动重绑新 primary，旧引用不复活。内核 `Click::resolve`/`submit` 在设备提交前复核 `TrackRef::visible`；新调用必须从 live registry 重新解析，失败不静默回退 `last_position`。可信工厂产品仅为两帧 `tracking::Predictor`；`register_tracking_algorithm` 只在宿主 Rust 调用，JSON 只可声明 metadata（`trusted_rust` 未注册时不可用），详见 `docs/TRACKING.md` 与 `docs/CONFIG.md`。

无参数、字段缺失或类型不对时，程序轮以明确原因失败（`round.aborted` 的 `reason` 写明缺哪个字段），不发任何设备请求。追踪引用指向的目标消失（不再 `Visible`）时 `program_track_click` 拒绝，工具轮失败。

**选择器与数量（T2 首版契约）。** 菜单、解析器与执行器统一只承诺一次调用点一个成员：`count` 必须为 1，缺失、0、大于 1 或非整数都明确拒绝；`count>1` 在解析器返回 `Unsupported`（“multi-select is not supported”），不会降级成单选或全选。**模型入口与宿主工具入口的 ids 上限分表：** 模型 Functions 的 `any` 菜单 `ids.maxItems=128`，与 `host/parser.rs` 的 `MAX_SET=128` 及 `docs/PROTOCOLS.md` 完全一致，129 个及以上在解析阶段返回 `Malformed`；宿主工具负载里的 `selector.ids` 独立上限为 256 项（见 `Selector::parse`），不是模型可调用的能力。宿主工具的 `selector` 是严格交集：`ids` 必须是正整数的非空无重复数组（最多 256 项），`kind` 必须是非空字符串并精确匹配，`label` 必须是非空字符串并做子串匹配；未知字段、空对象、空数组、错误类型和重复 ID 都拒绝。省略整个 `selector` 才表示不限制。含部分失效 ID 时策略是允许集取交集：只保留当前候选快照中仍存在的 ID，未知 ID 不报错也不扩展授权；`ids:["999"]` 为空交集，不产生预留或点击。实现见 `host/program/tools.rs` 的 `Selector`、`CandidateSnapshot::items` 与 `TargetSet::grant_where`。

`selector` 只限制本次 grant，不创建派生集合：所有 selector、任务和轮次共用同一份 `TargetSet`、同一候选观测和按 `TaskKey` 的账本。`ToolState::any_set_for` 仅为兼容原始探针保留，已标记 deprecated：它返回的是不受限制的共享账本集，仅用于读取同一账本的统计，绝不可被当成按 selector 限制的授权集合；需要共享集用 `shared_any_set`/`any_set`，需要过滤调用走工具入口或 `TargetSet::grant_where`。成员选择时，过滤条件与成员来自同一候选版本（`snapshot.version`、同一 `items`）；提交前用最新观测重新检查身份、位置、可见性和 selector，旧标签或旧快照不能复用。候选刷新仅替换同一 `CandidateSnapshot`，不会再捕获旧的 `items` 副本。

**任务身份（T3）。** 模型入口的 `any` 命令不接受 `task`/`scope` 字段；宿主为每个模型轮签发 `llm-auto:<Handle 调试身份>:<RoundId>`，包含内核 id、槽位、句柄代际和轮 id，因此不是可复用的“槽位+轮次”。没有共享声明时各轮/各 Trigger 各自独立。宿主工具入口的 `task` 字符串与可选 `scope` 是显式共享引用：不同已认证 Trigger 使用同一 `task`/`scope` 会进入同一任务的账本并按成员去重，不同 `scope` 或不同 `task` 互相隔离。作用域来自宿主调用负载而不是模型文本，模型不能从函数参数碰撞宿主任务。

**回执。** `ToolState::track_any` 按 `Stream` 记住签发租约的实际 `Arc<TargetSet>` 与 `TaskKey`；Host 终态结算只调用该账本的 `TargetSet::receipt`，并返回/检查 `Disposition`。成功且设备已报告成功才消费一次；明确未发生的失败释放；不确定、成功但缺设备成功报告、启动后无报告或超时进入隔离，不自动重试。只有实际登记了 pending any 回执的 `Stream`（`ToolState::has_pending_any`）才进入本路径；成功或失败的 `track` 工具流及 `kernel_body` 等其他 `HostResult::Stream` 生产者有自己的结算路径，不会被当作 any 未结算回执，也不会发 `tool.receipt_unsettled`。对 pending any 流：同一 `Stream` 的重复回执返回 `None`；`Unknown`/`Stale` 不会被当成已结算，宿主发出 `tool.receipt_unsettled` 事件携带 disposition/status。**迟到成功有两条路径：** 若租约先被 `sweep`/`refresh`/其他操作按 `expires<=now` 移除，随后回执调用 `TargetSet::receipt` 得到 `Disposition::Unknown` 并发 `tool.receipt_unsettled`；若回执本身是过期后的第一个账本操作且租约仍在表中，`DynamicState::settle` 直接按超时规则把预留结算为 `Quarantined`（已启动/设备报告成功但未确认），宿主看到的是正常 `Quarantined` disposition、不发 unsettled 事件。两条路径都 consumed=0、held=0、不重放，区别只是由谁先观察到过期。

**宿主任务生命周期（P1-2）。** 正式路径仍只用 `ToolState` 里那一个动态 `TargetSet`（`LedgerLimits::new(2_000_000, 60_000_000)`），没有第二套账本；接线集中在 `host/any_lifecycle.rs`。

- **自动刷新、到期优先与场景封存，不自动确认。** `Host::step` 在调度前调用 `refresh(now)` + `sweep(now)`：在途租约到 `expires_us` 即结算（未开始或设备报失败则释放；已开始/已报成功未确认则隔离），空闲已消费键到 `task_ttl_us` 回收。`ingest_candidates` 每次接受并发布候选观测后立即 `refresh(now)`，因此连续两次发布之间发生的成员消失再出现不会被跳过。**到期先于显式处置：** 回执、`refresh`、operator 的 confirm/release/resolve 都在同一账本锁内先应用 `expire(now)`；到达 `expires_us` 的已开始/未确认租约先按超时进入隔离并写入一次性通知队列，随后才执行 operator 动作。`release` 可以整键吸收本次刚隔离的项，但 `tool.quarantined` 仍先于 `tool.task_released` 发出；`resolve` 返回同锁内实际移除项的原因和进入时间，事件不会缺字段。`resolve(Released)` 移除最后一个未决成员后立刻在同刻重跑 `expire/reap`，已被隔离压住的到期 consumed TTL 当次清理，`stats` 与 `next_wake_us` 不滞后。**真实场景切换：** `BridgeEvent::Scene/Event` 使 epoch 改变时，`on_scene_changed` 先撤回候选，再在账本锁内封存旧动态场景（清空 snapshot/tasks、active scene 置空）；旧在途预留仍保留到回执或超时，但一律按 `Stale`（`Swept::stale`）结算，不写旧/新任务隔离、不发 `tool.quarantined`。因此新候选尚未抵达、source 为 `None` 的空窗不会误报隔离，旧隔离/任务也不占新场景槽位。封存旧场景以及库接受新 `Scene` 观察而清空任务账本时，同一把锁也会作废已清账本的待发隔离通知：即使走公开 `set_candidates` 直接注入/兼容路径，旧租约到期与新 Scene 观察在同一个 `refresh` 中相遇，也不会在 tasks/隔离查询已空后广播一条虚假的 `tool.quarantined`。正常 `release/resolve` 吸收或立即解析所需的通知不受影响。同 epoch 的 viewport/DPR 变化只重配区域与年龄，不清任务账本。`Host::next_wake_us` 合并 `TargetSet::next_deadline_us(now)` 的最早租约/空闲任务到期时刻（隔离项没有超时，不会空转唤醒）。一次成功 `any` 流只把设备报告与宿主 `Receipt::Success` 形成 `Consumed`，绝不等于逻辑任务完成；已消费成员继续阻塞同一任务键，直到显式确认或释放。
- **显式操作者能力。** `Host::authorize_any_task_operator(actor) -> Result<AnyTaskOperator, AnyTaskRefusal>` 签发只属于该 Host 的不可伪造 Rust 能力（`actor` 为 ≤96 字节的 ASCII 审计 token）；`actor()` 只读，`Host::revoke_any_task_operator` 撤销该精确能力及其克隆。能力不进入模型上下文、不是模型工具，也不随 checkpoint 恢复；live `hr-host` 只有显式给出全部 operator CLI 选项时才在 Host 控制线程铸造它并启动经 token/Host/Origin 校验的回环端点（`docs/OPERATOR-CONTROL.md`），默认不授权、不监听、无路由，且与面板 `/estop` 独立；另一个 Host 签发的能力、已撤销的克隆和未签发能力都被拒绝为 `Unauthorized`。这些公开方法是可信嵌入方的操作者边界，不授予任何 Trigger/模型调用权。
- **`Host::any_task_confirm(operator, task, now)`：** 先按 `now` 应用到期再判断：活预留按该键在**所有 Scene** 尚未结算的 reservation 计（包括场景切换/封存后旧 Scene 仍保留到回执或超时的预留），隔离按该键成员计；仅当二者皆无时成功，清空已消费并回收空键，返回 `Confirmed { consumed }`。存在任一 Scene 的活预留则 `InFlight`（优先），否则有隔离则 `Quarantined`，否则没有可释放内容则 `NothingToConfirm`，均不执行确认。拒绝不会回滚同刻已先结算的超时/TTL（例如没有其他活预留时，到期租约刚转为隔离并发 `tool.quarantined`，随后 confirm 返回 `Quarantined`）。确认意味着操作者已查明整个逻辑任务完成；之后同 `task`/`scope` 的显式新调用是新逻辑任务，可再次选择成员。
- **`Host::any_task_release(operator, task, now)`：** 在同一账本锁内先应用超时、再检查该键在**所有 Scene** 是否仍有活预留（旧 Scene 未结算的 reservation 同样计入）；有则 `InFlight`，不执行整键释放（此时可以已有到期项先进入隔离并由 `tool.quarantined` 报告，不回滚；避免旧效果尚未落定就重用同一键）。无活预留时清除已消费与隔离成员，返回 `Released { consumed, quarantined }`（计数包含本次到期后立即被吸收的隔离项）；已经为空则为 `NothingToRelease`。释放不重放动作，也不声称动作已发生。
- **`Host::any_task_resolve_quarantine(operator, task, member, resolution, now)`：** 先应用到期，再只处置该键该成员的隔离项。若租约恰在此调用到期，先发 `tool.quarantined`，随后 `tool.quarantine_resolved` 仍带同锁捕获的 `quarantine_reason` 与 `since_us`。`Resolution::Consumed` 记为已消费并继续对该任务键去重；`Resolution::Released` 移除隔离、立即按同刻重跑 TTL/reap、允许下一次显式调用重选，但解析本身不触发任何效果；找不到为 `NotQuarantined`，不伪造成功。
- **增量观察、只读统计与事件。** 隔离转移在入账那个锁内进入有界 FIFO，`Host` 每次生命周期操作/步进仅 `take` 新通知，成本与新增项 K 成正比，不随常驻隔离数 Q 做快照差集（稳态 Q≤4096 也无 O(Q²) 扫描，旧项不重发；这是代码结构性质，不声称墙钟性能基准）。`Host::any_task_stats(task) -> LedgerStats`、`Host::any_task_quarantined(task)`、`Host::any_quarantined()`（按任务/进入时间/身份确定性排序）是显式只读查询，直接读共享账本；`Host::any_task_in_flight(task) -> usize` 是同一账本的只读 all-Scene 查询。**两种 held 口径：** `LedgerStats.held` 只数当前 active Scene 的预留（保持 reserve/quarantine capacity 与核心统计兼容）；`Host::any_task_in_flight(task)` 数该键在所有 Scene 的已登记未结算预留（含旧 Scene 尚未回执/超时的），operator `confirm`/`release` 的 `InFlight` 门与 operator HTTP `stats.held` 使用后者（见 `docs/OPERATOR-CONTROL.md` §5），因此旧 Scene 活预留期间 HTTP stats 不会显示 0 而 gate 却拒绝。新隔离项无论来自回执、超时还是恰在 operator 调用时到期，只发一次 `tool.quarantined`：`task_scope, task_id, member_namespace, member_object, member_generation, quarantine_reason(uncertain|success_without_device_success|no_device_report|unconfirmed), since_us`。隔离原因走专用闭集 token 字段 `quarantine_reason`（不复用自由文本 `reason`）；投影阶段就按同一闭集校验，合法值精确保留，非法/非字符串值被省略而绝不写入 `AuditRecord`/durable journal，手工伪造的已存记录仍由读回 validator 拒绝；同时 `tool.quarantined` 计入 failure（不确定结果）。成功处置发一次 `tool.task_confirmed`（`actor, task_scope, task_id, consumed`）、`tool.task_released`（另含 `quarantined`）或 `tool.quarantine_resolved`（`actor, task_scope, task_id, member_namespace, member_object, member_generation, resolution(consumed|released), quarantine_reason, since_us`）；被拒绝的请求不执行该处置、不伪造成功事件，先发生的到期仍照常报告。既有 `tool.receipt_unsettled` 保留。可选的本机 operator 控制面（默认关闭）对每次已认证成功读/处置另发 `operator.access`（`actor, operation, result`,可有 task/decision），所有进入控制线程的拒绝发 `operator.refused`（`operation, reason, authenticated`,已认证另有 actor/task）；它只复用既有 bus/AuditIndex，不建第二账本，拒绝不伪造任何 `tool.task_*` 成功事件；协议与默认关闭证据见 `docs/OPERATOR-CONTROL.md`。
- **恢复围栏。** 从 checkpoint 恢复的 Any 已消费/隔离项（含未决租约转换的 `Uncertain` 隔离）是 sticky recovered fence：首次/新的 Scene 观测、`seal_scene`、对象号重现、空闲 TTL、任务淘汰与再次 checkpoint 都不清除；只有新 Host 重新授权 operator 后显式 `any_task_confirm`（仅无隔离的 consumed 键）/`any_task_release`/`any_task_resolve_quarantine` 改变（`Consumed` 结果仍为 recovered consumed）。旧进程 operator 能力不随检查点恢复，返回 `Unauthorized`；恢复不自动 confirm/release/replay，也不重发 `tool.quarantined`。operator `confirm`/`release` 的 `InFlight` 门覆盖所有 Scene 的存活 reservation：恢复后的 consumed fence 在旧 Scene 在途预留仍未结算时不能被提前清除，直到该预留按回执/超时以 `Stale` 结算。快照/上限/报告计数与负例见 [ANYMATCHING.md](ANYMATCHING.md) 第 9 节与 [RECOVERY.md](RECOVERY.md)。

候选集合来自设备适配器的 `candidates` 回执。`Host::tools_mut().set_candidates(...)` 保留为兼容/测试的直接注入入口；正式生产来源是下面的宿主候选泵，两者写的是同一个 `CandidateSnapshot`。工具解析出的点击在设备桥里是坐标点击，没有元素元数据；要让默认安全策略放行，部署方需要装 `HitTestHook`（`host.bridge_mut().install_hit_test(...)`），或在 `HostConfig.security.policy` 里显式关闭 S20–S23。工具 Trigger 允许两个并发在途调用（`target.policy=parallel`、`schedule.max_inflight=2`，与内置程序入口的 `Access::Concurrent(2)` 对齐）；物理 HID/VIEW 资源仍由内核串行化，所以第二个调用会先被接纳、在资源可用时才进入账本预约。账本按任务/成员原子仲裁，不依赖队列顺序。

**生产候选来源（T1）。** 开启 `tools.candidates`（`enabled=true`，并保持 `tools.enabled=true`）后，`Host` 在每个 drive pass 的 `pump_candidates` 里自行发起并消费适配器的 `candidates` 请求，不再依赖任何外部调用 `set_candidates`：

- **末轮调用。** `any` 或 `track` 的工具 Trigger 用完 `max_fires` 或启动 `renew_mode=once` 的一轮后，所属采样器停止刷新并放弃在途请求。已获准的调用仍可用当前场景内有效的候选或追踪位置完成定位。权限、场景和时效检查照常生效。等待设备回执期间撤销 VIEW 或 HID 会清除对应观测，另一工具可独立刷新。
- **在途授权。** 候选查询与追踪画面采集各自记录签发工具的完整句柄和配置版本。即使嵌入方在下一次 `step` 前直接调用 `poll_device`，宿主也会在发布候选或解码画面之前检查当前绑定、版本、运行状态、到期时间和 RUN、FIRE、VIEW、HID 权限。两路分别判断。设备同批通知急停时，两路数据都不得发布。仍能匹配原票据、但签发者已无权接收的数据回包记一次 `candidate.rejected` 或 `vision.rejected`，代码为 `issuer_changed`。事件的 `trigger` 指向原发起者，`data.ticket` 和 `data.issuer_version` 标识原请求。设备失败仍记 `device_error`，已经放弃的票据仍按迟到回包处理。
- **请求与关联。** 宿主每发一次请求递增 `request` 序号，记下当时的 `generation/epoch/revision/viewport/dpr` 和实际请求的 CSS ROI（`tools.candidates.roi`，`null` 为整视口）；响应经 `DeviceBridge` 作为 `BridgeEvent::Candidates{ticket, reply}` 回到 `Host::ingest_candidates`。适配器回包携带 `epoch, revision, captured_ns, viewport{w,h,dpr}, roi`，全部与当前场景、当前视口和请求矩形逐一核对；任一不符按 `bad_epoch / stale_revision / viewport_mismatch / roi_mismatch / capture_expired / capture_in_future / metadata_missing / scene_changed` 拒绝，旧式只有 `items` 的回包不会发布。
- **原子发布。** `ToolState::publish_candidates` 每次最多接受 128 项。每项的 `object_id` 必须非零且唯一，`generation` 必须等于 `epoch`，候选框须完整落在列出的 ROI 和视口内。DPR 必须是与视口一致的有限正数，版本与采集时间不能回退。校验通过后，宿主在同一把锁内替换整个 `CandidateSnapshot`，保证场景、来源、授权信息、`items` 和物理像素 `members` 来自同一版本。`version` 只在发布成功或快照失效时前进。
- **可点击范围。** 对 CSS 横向区间 `[x, x+w)`，宿主只保留视口内满足 `x ≤ p / dpr < x+w` 的物理整数列 `p`，纵向同理。例如 DPR 为 0.25 时，CSS 区间 `[100,101)` 包含物理列 25，`[101,102)` 没有可用列。任一候选缺少可用行或列，宿主以 `bad_geometry` 拒绝整批，保留仍有效的旧快照。
- **迟到、乱序与有界等待。** 同一时刻最多一个在途请求；超过 `tools.candidates.timeout_ms` 未回即放弃（`candidate.rejected` code `timeout`，计入 `abandoned`），再发新序号请求。之后到达的旧 ticket 回包、序号不大于已接受请求的回包、捕获时间早于已发布水位或 generation 已落后的回包分别以 `late_observation / stale_request / stale_capture / generation_moved` 拒绝，绝不替换较新的快照。
- **失效与零盲点。** 场景身份（URL/epoch/revision/视口/DPR）任一变化、签发候选的 `any` 工具 Trigger 失去 VIEW 或 HID、紧停或设备断开，都会调用 `ToolState::invalidate_candidates`：快照立即变为 `None` 并推进版本。此时新的 `any` 调用找不到观测（`ConditionFailed`，零设备动作）；排队中的动态租约在最终 `TargetSet` 校验里读到 `None` 而拒绝；恢复只在新的场景重新发布合法回包之后发生。
- **调度与唤醒。** `Host::next_wake_us` 合并 feed 截止时间：feed 已启用且签发 Trigger 仍持 VIEW|HID、场景已观测、设备在线且未紧停时，无在途请求取 `next_due_us`，有在途请求取 `issued_us + timeout_ms`（已过期则 now+1）；vision 同样取自己的 `next_due_us` 或 pending timeout。`Host::run` 因此会自行在刷新与超时时刻醒来，不依赖任何其他模型/周期事件。超时、场景/revision 变化、撤权、断开、紧停而丢弃在途请求时，调用 `abandoned` 计数一次并通过 `forget_candidate_request / forget_capture_request` 从 DeviceBridge 票据表移除，避免旧 ticket 让 outstanding 永久累积；迟到回包仍按 `late_observation` 拒绝。
- **冷启动保护。** 候选 feed 启用且尚无快照时，宿主不能假定启动/适配器就绪比首个周期 `first_ms` 快。首个满足候选 feed 条件的 `step` 记下 `cold_start_since_us`；只要尚无快照且签发 Trigger 仍有 VIEW|HID、设备在线未紧停，契约配置的 **Periodic LLM Trigger** 在该步起 `tools.candidates.timeout_ms` 内被调度器跳过：due 保留、不消耗次数、不做 admission/fire，也不让 `next_wake_us` 空转；`next_wake_us` 同时给出该有界宽限到期时刻。同一 drive 仍照常拉取场景并发出第一个 candidates 请求；首个合法快照一旦发布（下一 step 的 poll_device 可见），下一 step 立即按原 due 触发模型轮，任何/track 已有真实观测。若宽限到期仍无快照，则恢复原调度语义：逾期周期轮照常触发并由 any/track fail-closed 拒绝（有界等待，不永久饿死）。首次快照发布、feed 关闭、失权、紧停或断开都会清除锚点；场景失效后重新拉取期间再次适用本轮宽限。该保护只影响显式开启 `tools.candidates` 时的契约 Periodic LLM 实例，不改外部/信号/Condition/Once 或其他程序 Trigger，也不改变 candidate 回包校验。
- **观测与性能。** 宿主线程只做有界本地校验与一次整值交换，不等待网络、截图或锁外推理；设备泵因候选/采集 ticket 保持在途而继续轮询。`candidate.requested / candidate.published / candidate.rejected / candidate.invalidated` 事件与 `Host::candidate_stats()` 记录 `requests, answers, published, rejected, invalidated, abandoned, last_request_us, last_answer_us, last_fetch_us, last_publish_us, last_captured_us, last_age_us, last_version, last_count, last_epoch, last_revision, last_dpr, last_roi, last_request, last_reject_code, last_reject, last_invalidated`。预约时的快照年龄由 `tools.candidates.max_age_ms` 约束（`Host::candidate_max_age_us`），超龄拒绝。

**场景修订与对象信息。** `Host::poll_device` 收到新修订号时立即撤回候选和追踪绑定、放弃在途采样，并清除设备桥用于对象安全检查的旧信息。即使随后直接调用 `dispatch_effects`，旧观测也不能用于新修订。仅修订号变化时保留当前代次、任务账本和无关事件。宿主采样经过完整校验并发布后才更新设备桥的对象信息。直接调用 `DeviceBridge::request_candidates` 仍可查询对象信息，回包必须匹配在途票号、当前页面代次与修订号。

**适配器视图生产者（track）。** 启用 `tools.vision.enabled` 后，`Host::pump_vision` 按 `scale=css` 采集 `tools.vision.roi` 指定的区域，未指定时采集整视口。等待上限为 `timeout_ms`。两种构建都要求回包格式和尺寸与请求一致，最多 4,000,000 像素。

- 启用 `browser-host` 的宿主请求 JPEG，压缩数据上限为 4 MiB。
- 没有 `browser-host` 时，嵌入式设备需支持 `raw`，每像素按 R、G、B、A 各一字节紧密排列。长度必须恰好为 `4 × 宽 × 高`。宿主转换为 BGRA，保留透明度。仅支持 JPEG 的设备请配合浏览器构建使用。

追踪需要设备随每帧提供 [`geometry`](COORDINATES.md)。`scale` 必须为 `css`，`roi` 与请求一致，`origin_dev` 等于请求矩形的左上角。CSS 缩放的换算系数为 1，即使设备像素比为 1.5，采集区域从 (10, 20) 开始时也应报告 (10, 20)。图像尺寸须与帧一致，视口和设备像素比须与采集场景一致。缺失时记 `geometry_missing`，不一致时记 `geometry_mismatch`，两者都在解码前拒绝并记录票号与签发版本。过去省略几何信息的嵌入式设备需要补报这些字段才能使用追踪。

`Host::ingest_vision_capture` 将转换后的 BGRA 写入 `ToolState::view` 帧池。格式或尺寸不符会返回 `bad_frame`，解码失败或原始像素长度不符会返回 `decode_failed`，超限返回 `frame_too_large`。拒绝时不发布视图。`Host::vision_stats()` 记录采集、年龄、锁等待和拒绝原因。

视图中的图标复核、`TrackRef::position` 和 `vision.track_bound` 事件都使用视口 CSS 像素。宿主绑定的追踪动作在入队和最终预约时分别用最新测量中心乘以该视图的设备像素比，四舍五入到物理像素，供内核检查和派发。设备桥再按场景像素比换回 CSS 坐标。直接用物理像素帧创建的追踪器保持原有单位。

候选列表和图像各有时限。使用候选身份绑定的追踪器在提交点击前，还会核对当前列表的签发权限、采样年龄、命名空间、对象、代次和中心。等待指针期间若同一对象在原位刷新，点击仍可继续。若候选被撤回、对象被替换或位置已变，旧测量不能发出点击。候选年龄等于 `tools.candidates.max_age_ms` 时仍可用，超出即拒绝，即使图像仍然有效。此检查只尝试读取一次本地快照，读取失败也会拒绝。

已绑定的 tracker 在同一帧上调用 `observe`。未绑定的 `tools.vision.tracks[]` 按精确 `label` 从最近候选快照取得对象身份（namespace/object/generation）与中心，提取 `icon_px` 方形图标。`tracking::Tracker::start` 要求图标命中中心与当前候选中心一致，成功后通过 `ToolState::bind_track(name, reference)` 绑定。点击使用跟踪到的测量位置。场景变化、签发 `track` 的 Trigger 失去 VIEW/HID、断开或急停都会解除绑定并清空在途采集。可查看 `vision.requested`、`vision.frame`、`vision.track_bound`、`vision.track_lost`、`vision.rejected` 和 `vision.reset` 事件。

宿主在解码前以及解码后、更换帧池前核对 `tools.vision.max_age_ms`。采样开始时间为零或晚于回执处理时间时，按本次请求的签发时间保守计龄。解码后的复核按宿主注入时钟的当前读数（与本次回执处理时刻取较晚者）重新计龄，恰好达到上限仍可发布，超过上限则按发布时刻年龄拒绝；`vision.frame` 的 `age_us` 与 `Host::vision_stats().last_frame_age_us` 记的也是发布时刻年龄。超限回执记为 `vision.rejected`（`frame_expired`），附带原始票号和签发 Trigger 版本，不创建、替换或推进帧池。解码后、年龄判定前还会按同一发布时刻复核签发者是否仍有效、是否已急停或断开；失效以 `issuer_changed` 优先拒绝。发布和取得该帧引用共用一次非阻塞加锁，后续发布不会改变这次交给跟踪器的帧。

r2 细节：capture 固定 `caret = initial`（不隐藏光标），Chrome 的截图路径因此不修改被观察 DOM，不会自行产生 mutation/revision；真实页面自身 DOM 变化仍由适配器的 `mutation` 事件推进 revision（不丢弃）。`Host::next_wake_us` 为 vision 刷新与 timeout 提供定时唤醒。同步 JPEG 解码在池锁之外运行，并在解码前限制压缩字节 ≤4 MiB、像素 ≤4,000,000（超限拒绝 `frame_too_large`）；`publish_view` 用 `try_lock`，池被读方占用时丢弃该帧（不阻塞宿主），帧拷贝范围由池尺寸限定。`ToolState::view(bounds)` 记录池的 CSS/viewport 边界；视口/DPR/ROI 变化导致 bounds 不同就重建新池（新 pool id、丢弃旧帧并解绑全部追踪引用），不会把新帧静默映射到旧矩形；错误尺寸的像素仍被 `publish_view` 拒绝。vision 的超时/reset 同样忘记桥票据并计 `abandoned`。

r3 细节：被超时/场景/reset 放弃的 vision capture 票据会在有界近期表（64）中保留。其迟到**成功**回包不会发布帧、不计 `vision.answers`、不清除或重排当前更新的 pending capture，而是记 `vision.rejected` `code=late_observation`（`rejected+1`、`last_reject_code/reason`）；迟到 **Failed** 同样经该路径记为 `late_observation`（reason 注明 failed after it was abandoned），不再落入 preroll 的未知 capture 失败路径。被放弃的 candidate 请求迟到 **Failed** 记 `candidate.rejected` `code=late_failure`（迟到成功仍由 `ingest_candidates` 记 `answers+1` 与 `late_observation`）。当前 pending 之外的真正未知票据仍走 preroll 原路径。`ToolState::view(bounds)` 因视口/DPR/ROI 变化替换帧池时，vision producer 在同一次 ingest 检测到边界变化并调用 `reset_vision(now, "view bounds changed")`：清空 `VisionFeed.active` 并解绑配置名（`vision.reset` 留痕），随后才在新池上观察/重绑；旧 active 不会在新形状的帧上被观察一次。


## 8. 场景状态


`SceneState` 保存 URL、标题、前台、可见、视口（含 `dpr`）、`epoch`、`revision`、导航与对话框。`observe`（`scene` 回执）与 `observe_event`（主动 `event`）都会推进 `generation`：代际一变，设备桥的候选列表失效，已经准备好的输入块也失效（见第 7 节）。`security()` 给出安全引擎读的场景；`viewport_roi()` 给出时间轴匹配用的物理像素视口。

## 9. 紧急停止

以下入口共用 Host 的一次性急停和收尾逻辑。

| 入口 | 路径 |
|---|---|
| 面板 `POST /estop` 与控制台紧急请求 | `Signals` 记录首个原因，通过 `StopHandle::stop_with_reason` 唤醒正在步进的 Host |
| 适配器 `estop` | `BridgeEvent::Estop` → `host.estop(reason)` |
| 宿主停止句柄 | `StopHandle::stop()` 的默认原因是 `stop handle`，无需开启语音 |
| 受信语音 Stop | 启用语音时，独立标志保留 `voice_stop` 和来源 |

控制台和面板只在登记请求与准许下一步时持锁。已获准的一步可继续运行到下个检查点。优雅停止让本步完成，紧急停止在批内分派、送出模型请求、启动程序和设备最终检查等位置生效。受理请求、Host 发出 `estop`、设备确认释放是不同时间点。进入外部调用后的动作仍须按回执结算。

定时与广播批次按每一项交出所有权。被急停截断的尾项通过内核正常失败路径归还名额，保留已经发生的准入、RPM 和生命周期记账。每个未分派项记 `trigger.dispatch_cancelled`，没有轮次、模型回执或虚构的设备结果。`step`、`deliver` 和 `deliver_with_model_text` 返回进入分派的数量，已开始但被打断的轮次计入其中，未提交的文本通道断开。一次性实例耗尽时仍可产生 `trigger.finished`，它表示实例结束。直接 `dispatch` 在终态收到调用方持有的 Turn 时返回已中止的轮次 ID，不发出新的 `trigger.fired`。

紧停后：不再发射新轮次；轮次表里仍持有 `Turn` 的轮次全部 `fail_round`（取消令牌已置位）；设备桥撤回未开始的 act、发 `estop`、释放按键；程序运行器与独占实例由它们自己的取消路径收尾；已发生的动作不重放。`estop` 事件带原因与来源。

## 10. 事件

宿主按 `docs/OBSERVABILITY.md` 第 2 节的字段名发射，序号由总线分配、严格递增：

`trigger.created`、`trigger.config_changed`、`trigger.state_changed`、`trigger.fired`、`trigger.finished`、`trigger.event`（广播事件机会的合并/丢弃回执：`outcome`、`source`、`name`、`reason`、`opportunity_us`、`at_us`、`waited_us`、`attempts`、`merged`、`merged_into`；additive，不参与原有轮次计数，不改写 `LatencyReport`）、`round.started`、`round.finished`、`round.aborted`、`effect.dispatched`、`effect.applied`、`effect.rejected`、`effect.uncertain`、`program.enqueued`、`program.started`、`program.finished`、`program.cancelled`、`frame.*`（预卷）、`estop`。

效果事件带 `round` 与 `effect_id`、`op`；`effect.queued` 由入队的一方发射（程序上下文或 T05 的意图处理）。

**准入事件。** 内核记下每次准入拒绝（handle、原因、时刻），宿主在每趟调度之后和 `deliver` 之后取走并发射（D-1）。记录不设上限、也不丢弃：宿主每趟都取，队列里最多是这一趟的拒绝数（不超过槽位数）。

- `admission.wait`：被拒的是契约配置的到期项、排队项（Periodic / Once / Grace / 欠账）或 Host 广播事件留下的 pending offer（Condition / Signal / External），宿主会再试。字段 `reason`（`concurrency limit reached`、`per-minute quota spent`、`voice quota or slots spent`、`burst does not apply`、`clock went backwards`）、`wait: true`（会重试）与 `waited_us`：从这一项**开始等待**算起——到期项是到期时刻（`next_due_us` 已不晚于当前时刻），排队项（`PendingGrace` / `owed`）是第一次被拒的时刻，待决事件是其原 `opportunity_us` / 首次失败时刻（不因重试刷新）；重试再被拒时报的是整段等待。宿主为每个等待中的 handle 记着这个起点：不再等待（准入成功）时在下一次报告里清掉，紧停时立即清空。Capped 的 pending 没有发生全局准入拒绝，故不伪造 `admission.wait`；其等待/合并/丢弃在 `trigger.event` 与 `EventLedger` 中。
- `admission.denied` 记录同步投递的本次拒绝，字段为 `reason` 与 `wait: false`。即使同一 Trigger 上已有等待名额的宿主广播，模型或宏通过 `signal_with_report`、`signal_named_with_report` 发出的同步信号也会得到独立的拒绝记录。宿主只重试原有广播。语音专路有自己的有界队列，是否等待另见 `voice.queued`。一次成功的语音投递也会保留此前其他通道的拒绝记录。宿主广播遇到目标不可用等终态时使用 `trigger.event` 的 `dropped` 回执。

两者都带 `trigger`；被拒的轮次没有 `round`（准入在轮次创建之前），所以 `LatencyReport` 里它们落在 `admission_waits_without_round` / `admission_waited_us_without_round`，并计入总 `waited_us.admission_us`（时延汇总与 admission 等待口径见 `docs/OBSERVABILITY.md` 第 4 节）。等待项记着拒绝时的生效配置版本、generation、到期时刻与可启动状态：暂停、过期、撤 FIRE、换代、改周期或改来源后旧等待立即被丢弃并清除其等待起点，`next_wake_us` 不再提供旧唤醒，新配置按契约重新尝试或等待（见第 2 节）。同一 handle 在重试时刻之前不再被提供给调度器，所以等待期间不会每步重复发事件；唯一例外是因并发名额或语音槽位被拒的等待在槽位释放时重新提供（见第 2 节），若仍被拒则报告整段等待，语音额度不足与 RPM 一样等对应池的真实退款。同一等待在同一 step 内可因槽位释放再被真正拒绝一次（原因转移，如并发转 RPM）：每条都对应内核的一次真实拒绝，获准轮次只扣费一次，详见第 2 节。时钟倒退的等待在 `now` 追平 `Kernel::admission_clock_floor_us()` 后被丢弃并重试；恢复前的倒退期间不发射、不扣费，也不把旧等待带过恢复点。

## 11. 给 T05 的接口

T05 在 `host/llm.rs`、`host/intents.rs`、`host/assembly.rs` 里实现模型轮，可直接使用：

```rust
// 轮次
let id = host.begin_round(turn, now);              // 接管调度器给出的 Turn
let round = host.round_mut(id).unwrap();           // 阶段、时间线、账本、文本、续订
round.phase = Phase::Executing;
round.timeline.sent_us = Some(now);
host.finish_round(id, Decision::Renew, now);       // 效果排空之后
host.fail_round(id, "transport failed", now);      // 断流 / 取消 / 紧停

// 内核（经 Harness）
host.kernel_mut().open_stream(turn, sent_us)?;     // 打开模型流
host.kernel_mut().tool_chunk(stream, id, bytes, end, now)?;
host.kernel_mut().first_token(stream, now)?;
host.kernel_mut().close_stream(stream, now)?;
host.kernel_mut().collect_stream(stream, &mut window)?;   // 成功时交回 Turn
host.kernel_mut().abort_stream(stream, now)?;             // 断流：未下发票据失效
host.harness_mut().tg(&mut turn, line, now)?;             // 管理语言
host.harness_mut().tg_call(&mut turn, arguments, now)?;
host.kernel_mut().commit_branch(&mut turn, delta)?;       // 提交分支
host.kernel_mut().signal(&caller, to, now, allow, admit);
host.kernel_mut().call(&caller, to, args, now, allow, admit);

// 设备桥
host.dispatch_effects(now);       // 提交并派发所有就绪作业（内部走 dispatch_next）
host.poll_device(now);            // 收设备消息、结算回执
host.bridge_mut();                // 请求 scene / candidates / capture，或安装审批与命中测试钩子
host.bridge_mut().track_local(stream);   // 跟踪程序效果流，结算后自动 collect_local

// 其它
host.bus();            // 事件总线（克隆共享环形缓冲）
host.scene();          // 场景状态（epoch / revision / 代际）
host.rounds();         // 轮次表
host.kernel() / host.kernel_mut() / host.harness() / host.harness_mut();
host.register(slot, ring, rights, config, now) -> Result<Handle, RegisterError>;
host.dispatch(turn, now) -> RoundId;      // 路由一个内核交给宿主的 Turn（例如调用的子轮）
host.wake();                             // 传输事件 / 面板请求从别的线程唤醒宿主
host.model_configured();
host.kernel().admission_charges();       // (累计记账次数, 累计拒绝次数)
host.kernel().admission_inflight();      // 当前占用的模型并发槽数
host.config();

// 预卷
host.preroll().prepared();
host.preroll_mut().take(kernel, &BlockRequest { trigger, version, deadline_us, feed_id, geometry, allow_unknown_geometry }, now, bus);
host.preroll().timeline();

// 工具程序（T05 的 Any / Track 意图）
let (round, reply) = host.signal_tool("any", &caller_turn, json!({"task":"…","count":1}), now)?;
host.signal_tool("track", &caller_turn, json!({"track":"…"}), now)?;
host.tool_handle("any"); host.tool_handle("track");
host.tools_mut().bind_track(name, track_ref);
host.tools_mut().set_candidates(snapshot);
host.bridge_mut().install_hit_test(hook); host.bridge_mut().install_approval(hook);
host.bridge_mut().set_policy(policy);
```

宿主保证：

- 模型轮由调度器产生（I2）；T05 只负责“执行”一段与意图处理。
- 没有配置模型传输时，宿主不会产生模型轮，`model_counters()` 为 `(0, 0)`。
- `dispatch_effects` 先同步 `validity.guards` 的声明安装，再内部使用 `Kernel::dispatch_next`：最终守卫在取得资源之后、适配器提交之前运行；守卫通过则立即提交，不会再排队，缺失/过期/无权安装以 `ConditionFailed` 拒绝并带具体原因。
- `estop` 会取消所有仍由宿主持有 `Turn` 的轮次；T05 若把 `Turn` 交给别的组件，必须自己保证紧停时归还。

## 12. 配置

`HostConfig` 的每一节都可选，缺省即默认；未知字段被拒绝。
`HostConfig::check` 和 `from_json_str` 读取原始 JSON 时拒绝同一对象内重复的键，包括转义后同名的键。传给 `from_value` 的对象已经解析，无法再辨认原文中的重复键。

| 节 | 内容 |
|---|---|
| `clock` | 起始微秒、空闲兜底唤醒间隔 |
| `concurrency` | 槽位数、模型准入（缺省不设准入）、内核回执缓冲 |
| `device` | 采集格式与质量、场景观测有效期、`act` 的 `ttl_ms` 上限、在途请求上限、设备泵在途轮询间隔与空闲阻塞上限 |
| `model` | 是否启用模型、供应端、模型名、输出上限、目标 TTFA（T05 读取） |
| `programs` | 调用超时、队列满时的重试间隔、进程内程序运行池的常驻线程上限 `pool_long_workers`（默认 64，0 关闭）、托管程序目录 |
| `preroll` | 时间轴容量与保留窗口、编码线程数、采集提前量 |
| `tools` | 是否安装工具程序与它们的槽位 |
| `panel` | 是否启用面板与回环地址（T07 读取） |
| `observability` | 事件总线容量、JSONL 路径、时延样本数（后两者由 T07 / T05 读取） |
| `budget` | 跨 Feed 的图像预算（T05 的组装读取） |
| `security` | `security::Policy`（默认最小授权） |

## 13. 测试

`kernel/tests/host_bridge.rs`（设备桥）、`host_program.rs`（程序轮）、`host_preroll.rs`（预卷）、`host_loop.rs`（宿主循环）都用 `host::testing::RecordingDevice` 与合成帧，不启动浏览器、不发网络请求、不调用真实模型。`host_loop.rs` 里与循环有关的用例覆盖：唤醒落在 `step` 期间、落在取期限之后阻塞之前（各 500 次并发窗口，0 次丢失）、适配器 `estop` 与程序消息、每条“到期但不推进”的状态不提供过去的期限、队列满的退避重试、被准入拒绝的到期项在一个惩罚间隔后启动、默认 `renew_mode=explicit` 的实例静默后在 `run()` 里启动 Grace 轮。

`host_preroll.rs` 另有四个编码池生命周期用例：无图路径 200 步不创建池；已初始化的预卷（窗口已计划、采集已发出、帧已入轴）在第一块提交之前不创建池；第二个窗口复用同一个池、宿主销毁时回收；紧停后不再计划采集、也不创建池。

P1-F 之后 `host_preroll.rs` 多了两个用例：块在期限之前就准备好、期限那一刻由提前捕获的帧服务且就绪块已入库；模型轮取到块时从就绪存储命中。`World` 构造后先等场景观测（设备泵在自己的线程上回答），用例不再依赖它多快到达；`an_initialized_pre_roll_creates_no_pool_until_a_block_is_submitted` 的断言点从“期限前 20 ms”改为“期限那一刻的采集发出之前”，因为块现在在期限前就提交。`media_timeline.rs` 多了两个 `select_prepared` 用例。

## 14b. 变化驱动本地采集（P07/G-18）

新增 `source.kind = frame_change` 与宿主本地变化 watcher；本地采样不新增固定模型 FPS 字段，只有 settle / max_wait / anchor 的 `Emit` 才走既有 admission/RPM/Ring 启动轮次。算法版本 `hr-change-tile-v1`、阈值表、冷却/基线/切镜/权限与锚点规则见 [CHANGE.md](CHANGE.md)；契约字段见 [CONTRACT.md](CONTRACT.md)，宿主资源上限 `capture.change.*` 见 [CONFIG.md](CONFIG.md)。

复核 r6 之后又补了：几何不符时 `take` 清掉该 Feed 的就绪块（既有 `a_geometry_change_invalidates_a_prepared_block` 加了断言）、撤 VIEW / 场景变化 / 紧停 / 过期各清空就绪存储、命中时宿主线程零编码（`Host::image_url_calls()` 计数不变）、未命中回退到宿主线程编码；`media_timeline.rs` 另有旧场景不借用、保留窗口、`range_ms` 与 `at_ms` 由提前帧服务三条。

## 14. 模型可见易失提示（P01/P02）

- **时钟**：每个正式模型轮在最终请求的易失尾缀带一行 `[HR_CLOCK] now_ms=<floor(now_us/1000)>`。它只由宿主时钟生成，不读取系统墙钟，不是 Trigger 字段，也不写入 `round.suffix`、提交的 CachePoint、归档或历史。三协议（Functions/Compact/Symbols）都作为本轮最终用户文本的尾段发送；下一轮使用新的 now。
- **`tg sleep <delay_ms> [json]`**：仅 Ring 0 与 `management=true` 的完整语法 Ring 1 模型轮可见/可用；Ring 1 默认与 Ring 2 返回 `ring` 错。delay 是严格十进制整数 1..=3600000 毫秒。命令等价于对来源自身 `get New + Commit + Stop`：在 `floor(now_us/1000)+delay` 以现有 `self` 锚创建一个延迟到本轮提交才激活的一次性模型子代，并 `stop fire` 当前来源（不再补 Grace）。子代继承来源的任务配置与限额，但身份是新空闲槽位、source 为 `once.at_ms`、`max_fires=1`、预算类是 shared/无 burst（不抢占父代的 voice/burst 所有权）。可选 JSON 是 `new self` 式 patch，不能改变锚/源或放宽来源的 expires_at_us。回执为 `{ok,id,kind,ring,deferred:true,at_ms}`；本轮失败/断流/撤 COMMIT 或撤权会回收预留，不产生幽灵轮。
- **`[SYS_GRACE]`**：只在真实 Grace 确认轮的原生模型请求出现一次。文案说明这是自动静默停止前唯一确认轮、已完成请显式 `tg stop`、否则继续/续订、不要重复已做副作用，并明确 `renew` 不增加 fires/lifetime。普通轮、显式 stop 轮、已撤权/到期/暂停/耗尽均不出现；不写入提交历史。
- **`[TG_AGING]`**：仅周期、非一次性、有限 `max_fires`/expires、当前 Running 且非 Grace 的模型轮；`fires=<本轮前已完成>/<max> remaining=<含本轮剩余> ttl_ms=<floor剩余毫秒>`。默认 `NoticeConfig`：`aging_fire_remaining=3`、`aging_fire_used_pct=75`、`aging_ttl_ms=3000`，可在顶层宿主配置 `notices.{aging_fire_remaining,aging_fire_used_pct,aging_ttl_ms}` 调整（宿主策略，不是 Trigger leaf，模型不能通过 tg 修改，也不授予轮数或寿命）。`max_fires=5` 的请求 1–2 无提示，请求 3 起 `fires=2/5 remaining=3`。TTL 只在 `expires_at_us-now <= 3000ms` 后出现并递减；没有单调时钟或无有限到期时不显示假 TTL。显式续订模式文案建议 `extend/reincarnate/new` 并说明当前 `renew` 不改 max_fires/TTL；`renew_mode=auto` 文案说明无需续订、到期自动停。`extend` 成功下一轮使用新值/提示消失，被拒则越权无效果；`renew` 不清提示；`reincarnate` 新代从零计数重算；不同 Trigger 只看到自己的 id/限值。
- **不污染历史/预算**：提示由 `host/notices.rs` 生成，在 `host/llm.rs` 组装后、`ModelTransport` 前追加到最终 `ModelRequest.input` 的末条用户文本；装配只为 token 预算临时压入同文本占位并在生成提交后缀前移除。`round.suffix`/`commit_suffix`/CachePoint/归档 JSON 不含提示；重装配或 Compaction 重试使用新构建的请求，每条只注入一次。

`host_program.rs` 另有五个运行池用例：预热后 20 次调用只多一条长线程；程序体 panic 只产生一个终态、不留 `running`、worker 存活；被取消的调用只产生一个终态；池满时轮次以 `no program thread` 失败并交还 `Turn`；紧停取消所有在跑的调用。`host_llm.rs` 的排空用例用测试自己驱动的传输（`ManualTransport`），事件在 `send` 返回时已在轮次的队列里，不依赖线程与时序；其中一例断言流在没有终态事件时关闭会唤醒宿主并以原原因结束轮次。
