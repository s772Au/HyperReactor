# AnyMatching 动态目标集合

本文说明 `kernel/src/targets.rs` 里动态 AnyMatching 的语义：集合成员如何在拿到资源时重新求值、成员身份规则、逻辑任务键、预留状态机、不确定回执的处置，以及账本上限。实现与测试见 `kernel/src/targets.rs`、`kernel/tests/anymatching.rs`。

## 1. 两种集合与入口

| 集合 | 构造 | 成员来源 | 去重 | 消费 |
|---|---|---|---|---|
| 已发布集合（旧） | `TargetSet::new(region, max_age_us)` | 宿主 `publish` 的快照 | 集合内一份账本 | 设备回执成功即消费 |
| 动态集合（新） | `TargetSet::with_source(region, max_age_us, source, limits)` | `CandidateSource` 的最新观测 | 按逻辑任务键 | 设备报告成功且宿主确认成功才消费 |

两种集合的入口互不通用：

- 旧入口 `Kernel::program_any_click` 只服务已发布集合，行为不变。
- 新入口 `Kernel::program_any_click_dynamic(turn, &grant, task, now, check) -> Result<Stream, Turn>` 只服务动态集合。前置条件、晚绑定和最终验证与旧入口相同：目标必须是 Program 或 Function，调用方需要 `VIEW | RUN | HID`，授权必须属于 `turn.source`。授权上没有任务键时两个入口都拒绝。
- `TargetSet::grant_where(owner, filter)` 在同一账本上签发带有每次选择过滤器的授权：`filter(Candidate, version)` 在预约时对当前观测的每个可见未阻塞成员求值，`version` 是该观测版本；提交前对最新观测再做一次。`AnyMatching::scoped(task)` 保留过滤器。`grant` 等价于不加限制。各授权仍按 `TaskKey` 共享同一账本，过滤器不会创建派生账本，也不会改写共享观测。
- 动态集合上的 `publish` 返回 `false`。`with_source` 在任一上限为 0 时返回 `None`。
- 多个内核共享同一集合时，宿主必须让它们使用同一个单调时钟、看到同一个场景，并且不把同一个 `TaskKey` 用于逻辑上不同的任务。

## 2. 集合语义

**来源。** `CandidateSource::observe(now) -> Option<Observation>` 给出当前成员及其身份、位置、可见性。闭包 `Fn(u64) -> Option<Observation> + Send + Sync` 可以直接作为来源。`Observation` 含 `scene`、`version`、`captured_us` 和按偏好顺序排列的 `members`。`observe` 在集合锁内被调用：必须短、不阻塞、不采集画面、不做推理，也不得回调集合本身。来源应当返回最近一次已经取到的观测，而不是在调用里现取。

**预留时重新求值。** 每次预留都重新调用来源，用当前成员替换最近一次快照，再从当前成员里选。因此排队时还在的成员可能在拿到指针时已经消失，排队时没有的成员可能被选中。`TargetSet::refresh(now)` 让宿主在两次预留之间主动求值；`TargetSet::snapshot()` 返回最近一次被接受的观测。

**校验。** 下列任一条不满足，本次不预留，上一份快照保持不变：

- 成员不超过 256 个，身份在一次观测内不重复；
- 每个成员都在授权区域内，且 `id.namespace` 等于 `scene.namespace`；
- `version` 不为 0 且不回退（跨场景也不回退），`captured_us` 不回退；
- 重复的 `version` 必须带来完全相同的观测。

**时效。** `now - captured_us > max_age_us`，或 `captured_us` 在 `now` 之后，都不预留。

**选择。** 取来源顺序里第一个可见且未被阻塞的成员。不可见（被遮挡等）的成员仍然算在场，保持身份连续，只是不参与选择。

**提交前最终验证。** 设备启动前再求值一次：成员仍存在、仍可见、位置未变、场景未变，否则本轮放弃，预留随之释放。宿主的 `check(candidate, version)` 在取锁之前调用，`version` 是预留时的观测版本。预留自建立起超过 `lease_ttl_us` 仍未启动的，不再启动。

## 3. 身份规则

成员身份是 `tracking::Identity`：命名空间（页面或应用实例）、对象号、代次。

- **同一成员。** 身份出现在上一份快照里，就仍是同一成员，即使它移动过或暂时不可见。页面复用同一个 DOM 对象时，已消费的成员不会被再次操作。
- **新成员。** 身份不在上一份快照里，就是新成员：要么是新出现的对象，要么是间隔之后回来的对象号。
- **对象号复用必须换代。** 没有换代而在间隔之后回来的对象号，视为不同成员：所有任务键下该身份的已消费记录被清除，它可以再次被选中。隔离中和在途的身份不清除，继续阻塞，直到宿主处置。
- **场景。** `Scene { namespace, epoch }` 的任一部分变化即集合重置：快照和全部任务键账本（已消费与隔离）清空。跨场景不共享去重。旧场景的预留记录保留到回执或超时，但不阻塞新场景；它们的回执返回 `Disposition::Stale`，超时计入 `Swept.stale`，都不写入当前账本。

**边界。** 集合只能看到自己求值过的观测。成员在两次求值之间消失又回来、而宿主没有调用 `refresh`，集合看不到间隔，按同一成员处理。宿主应在每次场景或 DOM 变化时调用 `refresh`。同理，两次求值之间发生的对象替换（没有观察到间隔）无法识别，宿主必须按约定换代。

## 4. 逻辑任务键

`TaskKey { scope, id }` 由调用方给出。作用域是“同一集合、同一场景、同一 `scope`”：相同键的多个 Trigger、多轮、多个内核共享一份去重账本；`id` 相同但 `scope` 不同，或 `scope` 相同但 `id` 不同，互不影响。不同任务键可以同时持有同一成员，宿主不应让两个逻辑任务并发操作同一成员。

键的寿命有四种结束方式：

| 方式 | 接口 | 效果 |
|---|---|---|
| 成功确认 | `confirm_task(task, now)` | 释放键。清空已消费 |
| 显式释放 | `release_task(task, now)` | 清空已消费和隔离 |
| 空闲 TTL | `task_ttl_us` 内没有新的预留或消费，且没有在途和隔离成员 | 清空已消费 |
| 场景重置 | 来源报告新的 `Scene` | 清空全部任务键 |

`confirm_task` 在两种情况下返回 `false`：键有在途或隔离成员；键里没有可释放的内容（已消费和隔离都是空的，例如唯一一次预留以失败回执结束）。宿主无法从返回值区分这两种情况，需要时先调用 `ledger_stats(task)`。

在途预留不受键释放影响：它们继续阻塞，直到回执或超时。隔离成员在宿主处置前一直保留，因此有隔离成员的键不会被空闲 TTL 回收，也不会被淘汰；泄漏的隔离会一直占住一个 `task_limit` 槽位，槽位占满后集合对任何新任务键都不再预留。

## 5. 预留状态机

预留按轮次的 `Stream` 记账，`TargetSet::reservation(stream)` 可查。

```
Reserved ──设备未启动即放弃──▶ 释放
Reserved ──设备接受启动──▶ Started
Started  ──内核 job_done──▶ Reported（记录设备报告的成功或失败）

Started / Reported ──receipt(Success) 且设备已报告成功──▶ 已消费
Started / Reported ──receipt(Success) 且设备未报告成功──▶ 隔离
Started / Reported ──receipt(Failure)──────────────────▶ 释放
Started / Reported ──receipt(Uncertain)────────────────▶ 隔离

超时：Reserved → 释放；Reported（设备报告失败）→ 释放
      Started → 隔离；Reported（设备报告成功）→ 隔离

隔离 ──resolve_quarantine(Consumed)──▶ 已消费
隔离 ──resolve_quarantine(Released)──▶ 释放
```

**确认后消费。** 内核的 `job_done(ticket, success, now)` 只是设备报告：动态账本把它记为 `Reported`，既不消费也不释放。消费、释放、隔离只由宿主的三向回执 `TargetSet::receipt(stream, Receipt::{Success, Failure, Uncertain}, now)` 决定。原因是内核的布尔回执无法表达“不确定”，先自动处置再补回执会让不确定的动作被重放。

`Receipt::Success` 只有在设备已经报告成功时才消费。设备报告失败或尚未报告时，`Success` 回执不能消费，成员进入隔离（原因 `SuccessWithoutDeviceSuccess`），由宿主随后用 `resolve_quarantine` 处置。正常顺序是先 `job_done` 再回执。

回执返回 `Disposition`：已处置或从未预留的得到 `Unknown`；属于旧场景的得到 `Stale`。宿主工具层按 `Stream` 记住签发租约的集合与任务，只向该实例传递一次回执；`Unknown`/`Stale` 或未知 stream 不会被报告为已结算。

**超时。** 预留自建立起 `lease_ttl_us` 内没有被回执处置即超时。效果不可能发生过的预留被释放；效果可能发生过的预留进入隔离。`lease_ttl_us` 必须覆盖设备动作加上宿主的业务确认窗口。设备已接受启动、但始终没有设备报告就被丢弃的预留同样进入隔离。回执到达时租约已经超时的，不再按回执处置，而是按超时规则处置。

**宿主调用顺序。**

```rust
fn run(
    kernel: &mut Kernel, turn: Turn, set: &TargetSet, owner: Handle, task: TaskKey, now: u64,
) -> Result<Stream, Turn> {
    let stream =
        kernel.program_any_click_dynamic(turn, &set.grant(owner), task, now, |_, _| true)?;
    // 拿到指针时才选成员。
    let (ticket, _) = kernel
        .dispatch_next(|| now, |_, _, _| Submission::InFlight)
        .unwrap()
        .unwrap();
    kernel.job_done(ticket, true, now).unwrap(); // 设备报告
    set.receipt(stream, Receipt::Success, now); // 宿主确认业务结果后三选一
    kernel.collect_program(stream, Decision::Renew).unwrap();
    Ok(stream)
}
```

**锁。** 设备路径一律用非阻塞锁：预留、提交、设备报告（`job_done` 触发的 `finish`）和租约丢弃都不等待账本。账本被别的内核占用时，预留和提交使本轮失败；设备报告或丢弃拿不到锁时，预留保持未确认并按超时规则处置，同时计入 `TargetSet::unconfirmed_leases()`。宿主侧的 `receipt`、`sweep`、`refresh` 等调用会等待账本。来源、`check`、适配器回调都不得回调集合。

## 6. 不确定回执的处置

`Receipt::Uncertain` 把成员放入该任务键的隔离区：

- 不自动重试：隔离中的成员在同一任务键下不再被预留；
- 不自动释放：超时、空闲 TTL、对象号复用都不会清除它；
- 记为待处置：`ledger_stats(task).quarantined` 计数，`quarantined(task)` 列出每个隔离成员的进入时间和原因，`resolve_quarantine` 之前一直保留。

`TargetSet::quarantined(task) -> Vec<QuarantinedMember>` 是只读枚举，按进入时间、再按身份排序，供面板和宿主处置使用。`QuarantinedMember` 含 `id`、`since_us` 和 `reason`：

| `QuarantineReason` | 进入隔离的原因 |
|---|---|
| `Uncertain` | 宿主回执 `Uncertain` |
| `SuccessWithoutDeviceSuccess` | 宿主回执 `Success`，但设备未报告成功 |
| `NoDeviceReport` | 设备已接受启动但始终没有报告（超时或租约被丢弃） |
| `Unconfirmed` | 设备报告成功，宿主在租约 TTL 内没有回执 |

宿主显式处置只有两条路：`resolve_quarantine(task, member, Resolution::Consumed | Released, now)`，或 `release_task`。前者表示宿主查明效果确实发生（消费）或确实没发生（释放）；后者表示整个任务键作废。场景重置也会清空隔离，因为那是另一个场景的成员。

## 7. 账本上限与回收

`LedgerLimits` 的每一项都必须大于 0。

| 上限 | 默认 | 范围 | 到达上限时 |
|---|---|---|---|
| `consumed_limit` | 4096 | 每任务键 | 再消费时忘掉最早的一条；被忘掉的成员可以再次被选中 |
| `quarantine_limit` | 64 | 每任务键 | 隔离数加在途预留数达到上限后不再预留，直到宿主处置 |
| `task_limit` | 64 | 每集合 | 淘汰没有隔离和在途成员的键，按（最后活动时间，进入时间，`scope`，`id`）从小到大取第一个；没有可淘汰的键则不预留 |
| `lease_ttl_us` | 由宿主给出 | 每预留 | 见第 5 节 |
| `task_ttl_us` | 由宿主给出 | 每任务键 | 见第 4 节 |

预留记录在回执或超时后移除；空的任务键账本在没有在途预留后被回收。`TargetSet::sweep(now)` 主动执行一次超时与回收，返回本次释放、隔离、丢弃的旧场景预留和回收的任务键数量（`Swept { released, quarantined, stale, tasks }`）；每次预留、回执和上述宿主调用也会先执行一次。

## 8. 限制

- 间隔可见性依赖宿主及时 `refresh`（第 3 节）。
- 已消费按成员实例记账：间隔之后回来的同一身份是不同成员。
- 空闲 TTL 到期后，同一任务键可以再次操作此前已消费的成员；宿主应把 TTL 设得比预期轮次间隔长，并让确认窗口短于 TTL。
- 设备适配器、真实页面和 `tools.rs` 的回执模型没有改动：内核仍然只有布尔回执，不确定状态由宿主通过 `receipt` 表达。
