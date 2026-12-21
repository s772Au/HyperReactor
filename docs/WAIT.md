# 可中断的绝对 deadline 等待（`kernel/src/wait.rs`）

本文说明 T-WAIT（P0-C）交付的独立模块：它把“读代号 → 算期限 → 等待”这一步里的**等待**换成到点即返回、唤醒即返回、不丢通知、不忙等的实现。接入 `StopHandle` 由宿主核心负责人完成，本文第 7 节给出接入指南。

代码位置：`kernel/src/wait.rs`（模块）、`kernel/tests/wait.rs`（语义测试）、`kernel/examples/bench_wait.rs`（同机对照基准）。

## 1. 背景

性能审计（`HRt-Performance-20261218/REPORT.md` 3.1）实测：当前 `StopHandle::wait` 在 Windows 上多等 8–10 ms（1 ms 定时 P50 13.311 ms、20 ms 10.989 ms、100 ms 8.707 ms；高分辨率定时器实验版 0.476 / 0.521 / 0.689 ms）。这是 10 Hz Trigger 到期至调度 P99 15.998 ms 的主要来源之一。本模块只解决“等待后端多等”这一个量级，不改宿主循环、不改调度、不改 `StopHandle`。

## 2. API

```rust
use hyperreactor_kernel::wait::{Backend, DeadlineWait, WaitOptions, WaitOutcome};
use std::time::{Duration, Instant};

let w = DeadlineWait::new();            // 或 DeadlineWait::with_options(WaitOptions { .. })
let seen = w.generation();              // 必须在算期限之前读
let deadline = Instant::now() + Duration::from_millis(20);
match w.wait_until(deadline, seen) {
    WaitOutcome::Woken   => { /* wake() 或 stop() 改了代号 */ }
    WaitOutcome::Timeout => { /* 到点，没人通知 */ }
    WaitOutcome::Stopped => { /* 句柄已停止 */ }
}
```

| 成员 | 含义 |
|---|---|
| `DeadlineWait::new()` | 使用系统能提供的最精确后端；不失败，后端选择见第 4、5 节 |
| `DeadlineWait::with_options(WaitOptions)` | 显式选择后端（见第 6 节） |
| `backend() -> Backend` | 实际使用的阻塞原语：`HighResolutionTimer` / `WaitableTimer` / `Condvar`；定时器后端某一轮无法阻塞后变成 `Condvar` |
| `generation() -> u64` | 当前代号。**在算期限之前读**，这样两步之间的唤醒不会丢 |
| `is_stopped() -> bool` | 是否已停止 |
| `wake()` | 代号加一，并释放全部等待者；不停止 |
| `stop()` | 置停止位、代号加一、释放全部等待者；此后一律返回 `Stopped` |
| `wait(seen) -> WaitOutcome` | 无期限：只在被唤醒或被停止时返回 |
| `wait_until(deadline, seen) -> WaitOutcome` | 入口先比较代号，再阻塞到 deadline、被唤醒或被停止 |

另有测试专用的 `inject_fault`（`#[doc(hidden)]`，不是宿主契约），见第 8 节。

`DeadlineWait` 是 `Clone + Send + Sync`：克隆共享同一个代号、同一个通知对象和同一组内核句柄；最后一个克隆被丢弃时关闭句柄（`Drop`）。类型不泄漏句柄，测试 `the_kernel_handles_are_closed_on_drop` 用 `GetProcessHandleCount` 验证。

`WaitOutcome`、`Backend`、`WaitOptions` 都是 `Copy + PartialEq + Eq + Debug`。

## 3. 语义

1. **入口先比较代号。** `seen != generation` 时立即返回 `Woken`；`seen` 与当前代号相同才阻塞。所以落在“读代号”与“进入等待”之间的唤醒不会丢。代号先于期限比较：期限已过且代号已变，返回 `Woken`。每一轮都先比代号再看期限，所以**期限之后、等待者最后一轮检查之前**才完成的唤醒也会返回 `Woken`——通知不会被吞掉，是否到点由调用方按返回时刻判断。
2. **期限是绝对点。** 每一轮循环用单调时钟重算剩余时间（`deadline − Instant::now()`），不累加相对超时。被提前唤醒、虚假唤醒都不会延长等待；期限从调用入口算起也只是几微秒的读钟误差。
3. **停止优先且粘滞。** 已停止的句柄对任何 `seen` 都返回 `Stopped`，不再阻塞。`wake()` 与 `stop()` 都会让代号加一，所以“通知先于 wait”“连续两次 wake”都靠代号而不是通知对象来保证不丢。
4. **不忙等。** 每一轮都是内核阻塞等待（Windows）或条件变量等待（其它平台），没有自旋。
5. **不早退、不挂死。** 每一轮阻塞都有上界：Windows 由定时器 + 毫秒级兜底超时保证，其它平台由 `SLICE`（1 小时）保证。
6. **多等待者不丢通知。** 多个线程可以同时等待同一个句柄，一次 `wake()` 按登记数释放单位，每个等待者都会看到代号变化（通知不会丢）；但共用一个句柄不是设计用法，时机上可能晚到，见第 9 节。
7. **任何路径都不会睡过通知。** 装填或内核等待失败的那一轮**不阻塞**：它回到循环顶部，循环先比较代号再看期限；之后每一轮从循环顶部走条件变量（有界、可被唤醒）。无期限等待降级后同样可被唤醒。

### 系统休眠恢复

恢复无法在测试里可靠复现，行为由上面的循环定义，对所有后端一致：恢复后下一轮重新读单调时钟并与绝对期限比较——**已到期立即返回 `Timeout`，未到期继续等剩下的时间**；不会早退，也不会挂死，因为每一轮阻塞都有上界。测试 `a_gap_longer_than_the_deadline_returns_timeout` 用“线程空转超过期限”代替恢复来验证这条不变式。

## 4. Windows 实现要点

手写 FFI 声明（`#[link(name = "kernel32")] unsafe extern "system"`），`#[cfg(windows)]`，**不新增依赖**：

| 调用 | 用途 |
|---|---|
| `CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_MODIFY_STATE｜SYNCHRONIZE)` | 高分辨率可等待定时器（Windows 10 1803+） |
| `CreateWaitableTimerExW(..., 0, ...)` | 系统不支持高分辨率标志时退回普通可等待定时器 |
| `CreateSemaphoreW(NULL, 0, i32::MAX, NULL)` | 通知对象（计数信号量） |
| `CancelWaitableTimer` + `SetWaitableTimer` | 每一轮重新装填相对到期时间（负值＝相对，100 ns 单位） |
| `WaitForMultipleObjects(2, [信号量, 定时器], FALSE, 兜底毫秒)` | 一次阻塞等“通知 / 到点 / 兜底” |
| `ReleaseSemaphore(信号量, 已登记等待者数)` | 唤醒：每个等待者恰好消费一个单位 |
| `CloseHandle` | `Drop` 里各关一次 |

要点：

- **一个等待者登记一次。** 等待者在持有状态锁的情况下：比较代号 → `waiters += 1` → 取消并重装定时器 → 放锁 → `WaitForMultipleObjects`。通知者拿同一把锁：代号加一 → 读 `waiters` → `ReleaseSemaphore(waiters)`。因此一次唤醒要么被入口的代号比较看到，要么给这个等待者留了一个信号量单位，不存在“检查之后、阻塞之前”的空窗。
- **为什么用信号量而不是事件。** `CreateEventW` 的手动重置事件会被任意等待者 `ResetEvent`；当一个等待者已经看过代号、另一个还没消费通知时，前者的重置会把后者的通知清掉，让后者一直睡到自己的期限。计数信号量不会：每个等待者恰好消费一个单位，唤醒次数与登记的等待者数相等。
- **每次重装前先 `CancelWaitableTimer`。** 清掉上一轮可能已经置位但没人消费的定时器信号，保证重装后的定时器不会立刻返回。
- **兜底超时是请求值，不是精度保证。** `WaitForMultipleObjects` 的超时取“剩余毫秒 + 2”，但 Win32 的等待超时按**系统定时器分辨率**向上取整（默认 15.6 ms）。所以共享定时器场景下，先到期的一方实测超期 P50 约 **9.7 ms**（复核实测），而不是 2 ms——这是兜底本身的粒度，不是计时误差。多个等待者共用一个定时器时，后装填的定时器可能覆盖先装填的，兜底保证先到期的一方最迟在兜底处醒来并重算，不会挂死；单等待者（宿主循环）不会走到兜底，因为定时器本身到点就返回。
- **句柄常驻。** 定时器和信号量在 `DeadlineWait` 创建时各建一次，之后每轮只重装定时器，没有每轮建句柄的开销。
- **失败即降级，而且不在失败处阻塞。** 某一轮装填或内核等待失败时，这一轮**不在 `block` 里阻塞**：它把句柄标记为已降级并回到循环顶部，循环先比较代号再看期限；下一轮从循环顶部直接走条件变量（那里代号刚刚在同一把锁下比较过，没有空窗）。如果在失败处直接阻塞，落在“放锁之后、阻塞之前”的唤醒会被睡过去——复核的变异 M7b 复现为唤醒后 5.43 s 才返回。创建句柄失败 → 直接用条件变量。代号语义在任何降级路径下都不变。

## 5. fallback

| 情况 | 后端 |
|---|---|
| Windows，支持高分辨率定时器 | `HighResolutionTimer` |
| Windows，不支持高分辨率标志 | `WaitableTimer`（普通可等待定时器） |
| 非 Windows，或 Windows 上建不出任何句柄 | `Condvar`（`Condvar::wait_timeout`，同样的代号语义与绝对期限重算） |
| `WaitOptions::portable()` | 任何平台都强制 `Condvar` |
| 运行中某一轮定时器装填或内核等待失败 | 标记为已降级，之后每一轮都走 `Condvar` |

`backend()` 报告实际使用的后端：创建时确定，运行中某一轮定时器后端无法阻塞时变成 `Condvar`。

## 6. CPU 与功耗

高分辨率可等待定时器把定时粒度从系统默认的毫秒级降到亚毫秒级，代价是**内核要更频繁地唤醒线程**，在电池设备上会提高唤醒频率与功耗；它不改变系统全局时钟分辨率（模块不调用 `timeBeginPeriod`）。

> P09-9B 补充：`DeadlineWait` 本体仍按本节说明只阻塞不自旋（`wait.rs` 行为未改）。`Host::run` 在其上实现了有界的最后窗口混合等待：最多 4ms 的 `spin_loop` 覆盖真实绝对期限，用于吸收高分辨率定时器完成抖动；长周期主体与空闲 `None` 期限仍阻塞，并逐迭代检查 wake/stop 代号，通知不丢失、停止不延迟。该 4ms 上限是 `host/mod.rs` 的常量，不改变本模块的 API、后端或测试契约。

取舍：

- 宿主调度循环的等待以 1–100 ms 为主，多等 8–10 ms 直接吃掉到期到调度的预算，因此默认开启。
- 空闲等待（`next_wake_us() == None`）本来就没有期限，不受定时器精度影响。

可配置开关（由宿主或配置层决定，不由模块读环境变量）：

```rust
// 默认：高分辨率定时器（最精确）
let w = DeadlineWait::new();

// 省电：普通可等待定时器，仍然可中断、到点即返回，精度回到系统默认
let w = DeadlineWait::with_options(WaitOptions { high_resolution: false, native_timer: true });

// 最低：条件变量，跨平台行为一致，Windows 上同样多等约 8–10 ms
let w = DeadlineWait::with_options(WaitOptions::portable());
```

基准 `bench_wait` 会打印测量期间本进程 CPU 时间与整机忙碌率，可用来核对功耗影响（第 8 节）。

## 7. 接入指南（`StopHandle`）

现状（`kernel/src/host/mod.rs`，按当前 main `32d809b` 的行号）：

- `45`：`use std::sync::{Arc, Condvar, Mutex, PoisonError, atomic::{…}}`
- `114–121`：`StopHandle` 的文档
- `122–125`：`#[derive(Clone, Default)] pub struct StopHandle { inner: Arc<StopInner> }`
- `127–132`：`WaitState { generation, stop }`
- `134–138`：`StopInner { state: Mutex<WaitState>, wake: Condvar }`
- `140–223`：`impl StopHandle`（`new` 141 / `generation` 147 / `wake` 156 / `stop` 163 / `is_stopped` 170 / `wait` 182）
- `225–226`：`WAIT_SLICE`
- `1403–1426`：`Host::run`，其中 `1421–1423` 取期限、`1424` 是 `self.stop.wait(timeout, seen)`

改动范围（**由宿主核心负责人执行**）：

1. 删掉 `WaitState`（`127–132`）、`StopInner`（`134–138`）和 `WAIT_SLICE`（`225–226`），并从 `45` 的导入里去掉 `Condvar`（改完后它只剩这一处用途）；`Mutex`、`PoisonError`、`Arc`、`Instant`、`Duration` 仍被文件其它地方或新实现使用，保持不变。`122–125` 的结构体与 `140–223` 的六个方法改成转发：

```rust
#[derive(Clone, Default)]
pub struct StopHandle {
    inner: DeadlineWait,
}

impl StopHandle {
    pub fn new() -> Self { Self::default() }

    /// The generation a waiter compares against. Read it *before* computing
    /// the deadline, so a wake between the two is never lost.
    pub fn generation(&self) -> u64 { self.inner.generation() }

    pub fn wake(&self) { self.inner.wake() }

    pub fn stop(&self) { self.inner.stop() }

    pub fn is_stopped(&self) -> bool { self.inner.is_stopped() }

    /// Same contract as before: a wake is never swallowed, the timeout is
    /// measured from entry, and a wake-up that was not meant for this waiter
    /// does not extend it.
    pub fn wait(&self, timeout: Option<Duration>, seen: u64) {
        match timeout.and_then(|t| Instant::now().checked_add(t)) {
            Some(deadline) => { self.inner.wait_until(deadline, seen); }
            // 超出单调时钟可表示范围的期限：只能等通知（与旧实现的切片等待等价）。
            None => { self.inner.wait(seen); }
        }
    }
}
```

2. 上面这段与文字逐条对应：结构体只换 `inner` 的类型；六个方法签名不变、逐个转发；`wait` 仍然返回 `()`（`DeadlineWait::wait_until` 的 `WaitOutcome` 在这里丢弃）。**不要**把 `StopHandle::wait` 的签名改成返回 `WaitOutcome`——`1424` 的调用点按 `()` 写，改签名会连带改调用点。
3. 代号语义不变：`run()` 仍然**在 `step` 之前**读代号（`1405`），唤醒仍然只改代号并释放等待者，停止仍然粘滞。
4. `Host::run` 的期限换算（`1421–1423`）保持现状即可，误差只有读钟的几微秒。若要做到严格绝对期限，给 `MonotonicClock` 加一个 `instant_at(us)`（`origin + Duration::from_micros(us)`）并在 `run()` 里直接算 `deadline`，可以把这几微秒也去掉——这一步可选，属于宿主侧改动。
5. `StopHandle` 仍需 `Clone + Default`：`DeadlineWait` 两者都有，`new()` 走 `Self::default()` 与旧实现一致。要省电时给 `StopHandle` 加一个 `with_options(WaitOptions)` 构造函数，`Default` 保持不变。
6. 不改任何调用方语义：`wake()` / `stop()` / `is_stopped()` / `generation()` 的签名与含义不变。

## 8. 测试与基准

```text
cargo test  --offline --all-features --test wait
cargo run   --offline --release --all-features --example bench_wait            # 低负载对照
cargo run   --offline --release --all-features --example bench_wait -- --load 4  # 满载对照
```

`kernel/tests/wait.rs` 覆盖（每个情形都对三种后端各跑一遍：`DeadlineWait::new()`、`WaitOptions { high_resolution: false, native_timer: true }`（普通可等待定时器，仅 Windows）与 `WaitOptions::portable()`；期望值是返回值 + 时间界限）：

| 情形 | 测试 |
|---|---|
| 1 / 20 / 100 ms 无通知 | `a_deadline_without_notification_returns_at_the_deadline` |
| 1 / 20 / 100 ms 竞争通知 | `a_notification_racing_the_deadline_is_never_lost` |
| 提前 wake | `a_wake_before_the_deadline_returns_at_once` |
| 连续两次 wake | `two_wakes_before_a_wait_are_both_visible`、`a_second_wake_while_blocked_is_not_swallowed` |
| 通知先于 wait | `a_notification_before_the_wait_is_not_lost` |
| deadline 重设 | `a_new_deadline_replaces_the_old_one`、`the_deadline_is_absolute_not_measured_from_entry` |
| stop | `stop_is_sticky` |
| 零长度 deadline | `a_zero_length_deadline_returns_at_once` |
| deadline 已过 | `a_deadline_that_has_passed_returns_at_once` |
| 休眠恢复（替代验证） | `a_gap_longer_than_the_deadline_returns_timeout` |
| 无期限等待 | `a_wait_without_a_deadline_ends_on_a_notification` |
| 提前结束的一轮不延长等待（每轮重算剩余） | `an_early_pass_does_not_extend_the_deadline` |
| 降级路径：失败那一轮的空窗里到达的唤醒 | `a_wake_in_the_window_of_a_failed_pass_is_not_slept_through`（仅 Windows） |
| 降级路径：超时 / 唤醒 / 停止语义不变 | `a_degraded_handle_keeps_the_semantics`（仅 Windows） |
| 多等待者 / 并发唤醒 | `concurrent_waiters_are_all_woken`（四个等待者全部被一次唤醒释放，带时限断言）、`a_waiter_that_starts_from_the_current_generation_is_not_starved`、`every_wake_is_observed` |
| `Send + Sync` | `the_handle_is_send_and_sync` |
| 后端选择与句柄关闭 | `the_backend_is_reported`、`the_kernel_handles_are_closed_on_drop` |

故障注入（测试专用，不是宿主契约）：`DeadlineWait::inject_fault(fault, hook)` 让**下一轮**按 `Fault::Degraded`（装填或内核等待失败，走降级路径）或 `Fault::EarlyWake(d)`（这一轮在 `d` 之后提前结束）执行，`hook` 在这一轮“已放锁、尚未阻塞”的空窗里运行。上面三个测试靠它把唤醒精确放进空窗、把提前结束的一轮固定在 200 ms。

三个变异都已被这些用例抓住（实测）：`release` 每次只放 1 个单位 → `concurrent_waiters_are_all_woken` 失败（等待者 5.01 s 后才返回）；每轮不重算剩余 → `an_early_pass_does_not_extend_the_deadline` 失败（等待被延长到 500.9 ms）；降级路径在失败处直接阻塞 → `a_wake_in_the_window_of_a_failed_pass_is_not_slept_through` 失败（唤醒被睡过 30.01 s）。

`kernel/examples/bench_wait.rs` 在同一进程、同一机器上交替测量“当前 `StopHandle::wait`”与“`DeadlineWait::wait_until`”的额外等待（1 / 20 / 100 ms，P50 / P95 / P99 / 最大值与样本数），第二张表是唤醒到返回的延迟，另外打印进程 CPU 时间与整机忙碌率；`--scale N` 放大样本数，`--load N` 起 N 个忙线程模拟满载。

## 8.1 实测快照

2026-12-18，骁龙 X Elite X1E78100（12 逻辑处理器），Windows 11 26300，`aarch64-pc-windows-gnullvm`，`--release --all-features`，后端 `HighResolutionTimer`。单位 ms；两张表都是同一进程内交替测量。

**无 `--load`**（测量期间整机忙碌 82.1%，含其它团队的构建进程，所以不是空机）：

| 时长 | 方法 | 样本 | P50 | P95 | P99 | 最大 |
|---|---|---:|---:|---:|---:|---:|
| 1 ms | 当前 `StopHandle::wait` | 400 | 13.200 | 15.520 | 17.646 | 20.055 |
| 1 ms | `DeadlineWait::wait_until` | 400 | **0.461** | 0.869 | 2.933 | 9.613 |
| 20 ms | 当前 `StopHandle::wait` | 200 | 10.562 | 15.030 | 16.444 | 17.317 |
| 20 ms | `DeadlineWait::wait_until` | 200 | **0.307** | 0.930 | 3.897 | 18.274 |
| 100 ms | 当前 `StopHandle::wait` | 100 | 10.233 | 22.919 | 28.779 | 41.071 |
| 100 ms | `DeadlineWait::wait_until` | 100 | **0.480** | 22.266 | 26.885 | 26.900 |

唤醒到返回（等待者已阻塞，100 个样本）：当前 P50 0.013 / P95 4.352 / P99 7.174，新模块 P50 0.010 / P95 0.033 / P99 1.491。测量 39.01 s 墙钟内本进程 CPU 0.047 s（0.12 %），说明等待是阻塞的，没有忙等。

**满载 `--load 12`**（整机忙碌 92.5 %）：两者的 P50 / P95 / P99 都被抢占主导（1 ms：29.682 / 43.174 / 50.662 对 21.000 / 35.573 / 44.922；20 ms：19.074 / 32.937 / 38.998 对 16.852 / 26.002 / 28.632；100 ms：33.505 / 57.126 / 85.695 对 27.962 / 51.214 / 112.434）。满载下新模块在 P50 仍占优，但 100 ms 的 P99 与最大值反而更差，属于饱和时的调度噪声，不能宣称满载长尾有改善。

**降级路径修复后的复测**（同一天晚些时候，整机忙碌 98.5 % 与 99.9 %，不是低负载）：新模块 P50 为 0.528 / 1.651 / 0.568 ms（98.5 %）与 1.566 / 4.356 / 4.186 ms（99.9 %），当前实现同场为 13.131 / 12.184 / 9.351 与 13.130 / 12.412 / 12.340 ms。两组都不能当作检查线（< 1 ms）的验收：机器饱和时 P50 会被抢占抬高。正常路径的代码没有变化（每轮只多一次原子读），差异来自负载。

## 9. 已知限制

- 真实休眠恢复没有测；行为按第 3 节定义。
- **多个线程共用一个 `DeadlineWait` 不是设计用法。** 通知不会丢，但信号量单位按登记数释放，后登记的等待者理论上可能取走先登记者的那一个，被取走的一方最迟等到自己的期限；共用一个定时器时，后装填的一方还会覆盖先装填的一方，让它最迟在兜底处醒来（兜底粒度见第 4 节，实测 P50 约 9.7 ms）。需要多个等待者时，**每个线程用自己的 `DeadlineWait` 实例**，唤醒方逐个 `wake()`；宿主只有一个等待线程，不受影响。
- `ReleaseSemaphore` 失败不会重试：等待者最迟在当前一轮的兜底超时后看到代号变化，不会丢通知，但会晚到。
- 定时器后端一旦在某一轮无法阻塞，句柄就永久降级到条件变量（`backend()` 会报告 `Condvar`），不会自动恢复；需要恢复时重新建一个句柄。
- 模块不读环境变量、不改系统时钟分辨率；是否使用高分辨率定时器由调用方通过 `WaitOptions` 决定。
