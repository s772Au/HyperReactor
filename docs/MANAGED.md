# 托管程序的受控部署生命周期（T-MP1）

本文说明 `kernel/src/managed.rs` 的 `Deployer`：受控提交、编译资源约束、产物哈希、异步部署与切换与回滚、版本回收、崩溃恢复、看门狗、单次调用撤权隔离、运行配额和临时目录清理。

不可信源码一律拒绝。本任务不实现不可信代码的隔离方案，只把接口和拒绝路径做清楚。

原有的 `prepare_trusted` / `Submission` / `Prepared` 接口和 `Kernel::bind_exclusive` 行为不变，旧测试和旧示例不需要改动。

## 1. 入口

```rust
let mut d = Deployer::new(root, ceiling, Runtime::TrustedLowIntegrity, id_base)?
    .with_policy(policy);
let id = d.submit(source, "rust", limits, TrustLevel::Trusted)?;
```

- `root`：宿主选定的部署根目录。
- `ceiling`：宿主给出的 `Limits` 上限，提交请求不得超出。
- `runtime`：`TrustedLowIntegrity` 或 `AppContainer`。AppContainer 创建进程失败即失败，不降级。
- `id_base`：本部署第一个内核程序版本号。宿主选一个不与自己的程序号冲突的区间。
- 每个版本对应一个内核程序号（`SubmissionId`），号不复用。

目录布局：

```
<root>/tmp-<id>/          临时编译目录：源码、编译器临时文件、编译产物
<root>/v<id>/worker.exe   版本产物
```

宿主应使用私有部署根目录，保证上级目录不被外部写入。部署器只在成功新建临时目录或版本目录后才获得该目录的清理权。目录同名冲突直接失败，不清理原有目录。清理时一次性消费该权利，版本回收不会删除后来复用临时路径的文件。目录句柄在使用期间禁止共享删除。外部文件锁造成清理失败时检查 CleanupFailed 报告；成功 Ready 的暂存目录清理失败也会在该版本就绪时以 `Report::CleanupFailed { id, path }` 上报，不会因构建/启动成功而丢失。版本目录在运行期间保留，回收时的清理失败同样上报。

## 2. 提交接口

```rust
fn submit(&mut self, source: &str, language: &str, limits: Limits, trust: TrustLevel)
    -> Result<SubmissionId, Reject>
```

校验按下面的顺序进行，任何一步失败都不会写盘、不会启动线程：

| 顺序 | 检查 | 拒绝 |
|---|---|---|
| 1 | 信任级别 | `Reject::UntrustedSource` |
| 2 | 语言白名单：`rust`、`cpp`，精确匹配 | `Reject::UnsupportedLanguage(name)` |
| 3 | 源码非空 | `Reject::EmptySource` |
| 4 | 源码字节数不超过 `policy.max_source_bytes`（默认 256 KiB） | `Reject::SourceTooLarge { bytes, max }` |
| 5 | 单文件、无依赖声明 | `Reject::NotSingleFile { line, declaration }`、`Reject::DependencyDeclaration { line, declaration }` |
| 6 | 请求的 `Limits` 不超过 `ceiling` | `Reject::LimitsAboveCeiling` |
| 7 | 在途部署数小于 `policy.max_deployments`（默认 2） | `Reject::TooManyDeployments { limit }` |
| 8 | 版本号空间未耗尽 | `Reject::RevisionSpaceExhausted` |

`Reject` 实现了 `Display`，错误信息写明原因。

### 声明检查

`validate_source(language, source)` 是词法级检查，不是解析器，也不是安全边界。它对已经决定信任的源码陈述“单文件、无外部依赖”这条规则。

| 语言 | 判为 `NotSingleFile` | 判为 `DependencyDeclaration` |
|---|---|---|
| Rust | `mod x;`、`#[path]`、`include!`、`include_str!`、`include_bytes!` | `extern crate`、`extern "ABI" {` 块、`#![feature]`、`#[link]`、`use` 的首段不是 `std` / `core` / `alloc` / `crate` / `self` / `super` |
| C++ | `#include "..."`、`#embed` | `#include <x>` 不在标准头白名单、`#import` / `import`、`#pragma comment(lib)` |

`//` 行注释、`/* */` 块注释和双引号字符串里的内容不算声明。

## 3. 信任级别

| 级别 | 含义 | 结果 |
|---|---|---|
| `TrustLevel::Trusted` | 宿主操作者审查过的源码 | 进入部署流程 |
| `TrustLevel::Untrusted` | 模型产物或任何未经审查的来源 | 无条件拒绝，`Reject::UntrustedSource` |

编译器仍拥有用户身份对应的文件读取权限。低完整性、源码检查和 Job 配额都不能保证私有文件不可读。即使选择 AppContainer 运行产物，编译阶段也不具备这个边界。部署始终拒绝不可信源码。

运行期权限位只约束通过内核发出的请求。受信工作进程仍可直接调用系统接口，`TrustedLowIntegrity` 只用于已审查源码。

## 4. 编译约束与产物哈希

### 编译约束

`Deployer` 和 `prepare_trusted` 都在后台线程调用 `native::compile_confined`。编译器使用低完整性受限令牌，工作目录和临时目录指向构建目录。环境仅保留系统、处理器和工具链搜索相关变量。启动失败时直接报错，不回退到普通令牌。编译器进程以 `CREATE_SUSPENDED` 创建，放入 Job 对象之后才恢复运行，所以编译器本身和它派生的子进程都受这些约束：

| 约束 | 默认值 | 执行方式 |
|---|---|---|
| `CompileLimits::timeout` | 120 s | 每 10 ms 检查，超时 `TerminateJobObject` |
| `CompileLimits::cpu_time` | 120 s | 每 100 ms 读 Job 累计用户态加内核态时间，超限终止 |
| `CompileLimits::memory_bytes` | 2 GiB | Job 对象 `JOB_OBJECT_LIMIT_JOB_MEMORY` 硬性上限 |
| `CompileLimits::output_bytes` | 256 MiB | 每 100 ms 统计暂存目录总大小，超限终止 |

Job 对象带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`：超时、取消、宿主崩溃时编译器及其子进程都会被终止。返回前等待 Job 内进程清空（最多 2 s），仍有残留时终止，再清理目录。编译器的 stderr 保留前 64 KiB，写入失败原因。

每轮先看进程是否已经退出，再检查超时：已经退出的编译器不会被判成超时。

编译器是 `PATH` 里的 `rustc` 或 `clang++`，参数与 `compile_async` 相同；`TEMP` / `TMP` / `TMPDIR` 指向暂存目录。

### Windows 受限编译目录的 Low mandatory label

如果宿主新建的目录已从父目录继承完全匹配的 Low 标签（文件和目录均继承，禁止向上写入），宿主会保留该标签，避免重复写入安全描述符。仅存在 Low 标签而缺少继承标志并不足够。读取失败或标签不匹配时仍须成功设置标签才能继续。该检查只用于原本需要设置标签的新建目录。

Windows 普通用户 `%TEMP%` 与普通部署根目录默认是 Medium 完整性标签。低完整性受限 rustc 受 mandatory no-write-up 约束，不能在未降标签的 Medium 目录创建临时文件。正式路径因此**只在目录确由宿主/本次调用实际新建时**用 `SetNamedSecurityInfoW(LABEL_SECURITY_INFORMATION)` 设置可继承的 Low mandatory label（SDDL `S:(ML;OICI;NW;;;LW)`）：`Deployer` 在 `Ownership::create` 成功新建自己的 fresh staging 后、写源码/启动编译器前只对该 staging 设 Low label；`native::compile_confined` / `prepare_staging` 只在 `create_dir` 返回新建成功时标它刚建的 staging（`prepare_trusted` 用此路径新建 build 目录）。成功编译出产物后，`TrustedLowIntegrity` 路径宿主新建自己的 `v<id>` 版本目录并在移入 `worker.exe` 前对其设置同样的标签（`AppContainer` 版本目录不改标签；其 fresh staging 仍标 Low 供同一低完整性受限编译器写入）。**caller 预存/已存在的目录（`AlreadyExists`）绝不被自动标标签，也不修改其已有内容或父目录；其原有访问条件保持不变，低完整性编译器可能因不可写而 fail-closed（不提供非受限 fallback）。** SDDL/安全描述符转换或设置失败都按构建失败处理，不继续启动编译器、不静默忽略。

- 只标记宿主/本次调用**实际新建**的一次性构建目录；**绝不标记 caller 已存在的目录（含其已有marker/内容/父目录），不修改父目录、部署 root 或用户 TEMP 的标签，不改 DACL/owner，也不放宽编译器的低完整性受限令牌与 Job 约束，没有非受控编译 fallback**。新轻量回归验证 existing dir + marker + parent labels 调用 `prepare_staging`/public `compile_confined` 前后不变（允许编译失败但标签不变）；fresh staging 由 `Deployer` 自己标且继承到子文件。
- rustc 在暂存目录创建的子目录、临时文件和 `worker.exe` 继承 Low label；`TrustedLowIntegrity` 移入同样标 Low 的版本目录后仍可被低完整性 worker 执行。普通 Medium `%TEMP%`/部署 root 下因此不再需要外部 `icacls` 或 `TEMP` 环境预置。
- 该自动机制只给宿主自己的构建目录降标签，并不使其他程序获得 Medium TEMP/root 的写权限；它也不是不可信源码的隔离方案。宿主必须保持部署根目录私有。
- **残余风险（TOCTOU/同用户低完整性进程，非本修复的授权边界）**：标为 Low 的暂存/版本目录可被同一 Windows 用户/会话中其他低完整性进程写入（若能定位并打开这些路径）；更高完整性进程本就可写入。受信源码编译期间到产物哈希/启动复核之间仍存在恶意同用户低完整性进程篡改 staging、rustc 输出或 `v<id>` 内容的 TOCTOU 风险。启动后的重哈希只能检出部分运行中产物被替换，不能认证源码/编译器产出的可信性，也不能防同用户内存/句柄级攻击。只部署已审查源码，不把 `TrustedLowIntegrity` 当恶意同用户隔离边界；编译器仍拥有用户身份的文件读取权限。

### 临时目录清理

`tmp-<id>` 在四条路径上都删除：

| 路径 | 行为 |
|---|---|
| 成功 | 产物改名到 `v<id>/worker.exe` 后删除 `tmp-<id>` |
| 失败 | 删除 `tmp-<id>` 和 `v<id>` |
| 超时 | 终止编译器 Job 后删除 `tmp-<id>` 和 `v<id>` |
| 取消 | 终止编译器 Job 后删除 `tmp-<id>` 和 `v<id>` |

删除带重试（40 次，每次 50 ms）。删不掉的目录以 `Report::CleanupFailed { id, path }` 报告。**成功构建/启动的 Ready 路径也会保留暂存目录清理错误**：`DeployEvent::Ready` 携带 `cleanup: Option<PathBuf>`，在版本进入 Ready 时同样加入 `CleanupFailed` 报告（与 `Deployed`/`Activated` 在同一事件处理批次可见）；失败、取消、超时和版本回收的清理失败也继续上报。`ready_reports_staging_cleanup_failure_while_successful` 在构建期间对暂存目录内文件持无删除共享锁，强制成功 Ready 后的清理失败并断言报告存在。

### 产物哈希

`native::sha256` 是自实现的 SHA-256（FIPS 180-4），没有新增依赖。

1. 编译完成后计算一次，记入版本记录（`Status::sha256`，小写十六进制）。
2. 工作进程启动并握手成功后，对运行中的产物再计算一次。Windows 锁定运行中的映像，两次一致说明启动的文件就是登记哈希的文件。两次不一致时终止进程，版本进入 `Failed`。
3. 重启和回滚需要重新启动进程时，启动前再复核一次。不一致时版本进入 `Failed`，原因写明 `artifact hash mismatch before relaunch`。

版本只有通过第 2 步才进入 `Ready`，才允许激活。

## 5. 部署状态机

| 阶段 | 含义 |
|---|---|
| `Compiling` | 已受理，构建线程正在写源码并编译 |
| `Starting` | 已编译并登记哈希，工作进程正在启动并等待握手 |
| `Ready` | 握手通过、进程存活，没有绑定任何 Trigger |
| `Active` | 已绑定 Trigger，新调用路由到这里 |
| `Draining` | 已被新版本替换，仍在完成在途和已排队的调用 |
| `Stopping` | 已请求终止，尚未确认退出 |
| `Unhealthy` | 进程已退出；产物仍可复核时可以重新启动 |
| `Failed` | 构建、启动或产物复核失败 |
| `Cancelled` | 构建或重新启动被取消 |
| `Retired` | 产物和目录已被回收 |

迁移：

- `Compiling → Starting → Ready`：构建、哈希、握手都成功。
- `Compiling | Starting → Failed | Cancelled`：构建、启动或复核失败，或宿主取消。
- `Ready → Active`：`switch`。原来的 `Active → Draining`，队列和调用都清空后回到 `Ready`。
- `Active | Draining | Ready → Unhealthy`：进程退出。
- `Unhealthy → Starting → Active`：回滚或崩溃策略要求重新启动。
- `Active | Draining | Ready → Stopping → Unhealthy`：主动停止、看门狗重启或配额处置。
- `Ready | Unhealthy | Failed | Cancelled → Retired`：回收。

### 异步部署

`submit` 校验通过后立即返回，构建、哈希、启动和握手都在后台线程 `managed-build` 里进行。事件经通道回传，`pump` 或 `wait` 把事件应用到版本记录。新版本就绪之前，旧版本照常处理调用。

### 切换

```rust
fn switch(&mut self, k: &mut Kernel, id: SubmissionId) -> Result<(), SwitchError>
```

- 目标必须是 `Ready`，或者是进程仍存活的 `Draining` 版本。
- 切换由 `Kernel::retarget_program(from, to)` 完成：内核是单写者，一趟调用把绑定在旧版本上的所有整程序 Trigger 改到新版本，没有轮次能看到半切换状态。
- 已经发射的轮次保留旧目标，继续在旧工作进程上完成；已排队的调用由旧版本排空。新调用落到新版本。
- 首次切换时在内核安装该版本（`install_program`），`active_revision()` 给出宿主绑定新 Trigger 应使用的版本号。
- 切换前用 `Kernel::retarget_allowed(from, to, &limits)` 逐个复核绑定在旧版本上的 Trigger：只移动整程序目标，Trigger 的权限位必须在新版本的 `limits.rights` 之内，目标版本不能是独占或已声明具名入口，准入仍须满足。不满足时拒绝（`SwitchError::TriggerRejected` / `RollbackError::TriggerRejected`）。
- 复核在安装和改写之前进行，被拒绝的切换不改路由，也不留下内核程序记录。
- 当前没有活跃版本、但仍有 Trigger 绑定在被放弃的版本上时（例如回滚目标复核失败），`switch` 先把这些 Trigger 改到新版本。

### 停止后的排队调用

版本不再派发之后（崩溃回滚、硬停、放弃、回收、重新启动失败），它在内核队列里的排队调用由 `Kernel::drain_program` 逐个失败，并报告 `Report::QueueDropped { id, calls }`。调用方收到取消，Trigger 的在途计数归零。

`pump` 对处于 `Stopping` / `Unhealthy` / `Failed` / `Cancelled` / `Retired` 的版本每次都排空，所以版本停止之后才入队的调用也不会挂住。`Draining` 和正在重新启动的版本不排空：前者的队列由旧进程继续处理，后者的队列等新进程就绪。

### 回滚

```rust
fn rollback(&mut self, k: &mut Kernel) -> Result<SubmissionId, RollbackError>
```

沿激活历史栈向前找第一个可恢复的版本，优先进程存活的。找到后立即切换路由：

- 进程还在：直接切回，调用落到旧版本。
- 进程不在：先复核产物哈希，再异步重新启动。重新启动就绪之前，新调用留在内核队列里。
- 找不到：`RollbackError::NoHealthyVersion`。

### 健康判定

| 判定 | 方式 |
|---|---|
| 握手 | `handshake_timeout`（默认 20 s）内读到 `ready` 行 |
| 启动后存活 | `switch` 时检查进程未退出 |
| 崩溃 | `pump` 发现进程已退出，或读线程读到管道 EOF |

### 崩溃恢复

工作进程意外退出时，`pump` 失败该版本的在途调用，把版本标记为 `Unhealthy`，并按策略处理：

| `CrashPolicy` | 行为 |
|---|---|
| `Restart` | 重新启动同一版本 |
| `Rollback`（默认） | 回到上一个健康版本；没有可回滚的版本时改为重启 |

自动重启次数受 `policy.max_restarts`（默认 3）限制，用尽后放弃并报告 `CrashAction::Abandoned`。每次都报告 `Report::Crashed { id, exit_code, action }`。

下面三种退出不会自动拉起，只报告 `Report::Terminated`：

- 绑定为独占实例的版本（`bind_exclusive`），包括撤 RUN 之后的退出。
- 宿主主动停止的版本（`hard_stop`）。
- 退出时没有任何 Trigger 绑定的版本。

### 看门狗

`Watchdog { call_timeout, hang_grace, on_timeout }`，默认 5 s / 5 s / `IsolateCall`。

| 情况 | 处置 |
|---|---|
| 调用在 `call_timeout` 内没有回复，`on_timeout = IsolateCall` | 只失败这一个调用；进程和其他调用不受影响；迟到的回复按顺序丢弃（`Report::LateReply`） |
| 调用在 `call_timeout` 内没有回复，`on_timeout = RestartWorker` | 失败该进程的全部在途调用并重启 |
| 被隔离的调用（超时、取消、撤权）在 `hang_grace` 内仍无回复 | 判定进程挂死（`Report::Hung`），重启 |
| 内核取消了轮次（例如撤 RUN） | 只隔离该调用（`CallIsolated { reason: Revoked }`），共享进程不动 |

`hang_grace = None` 时用 `call_timeout` 作为宽限。挂死检测不能关闭：协议没有请求号，不回复被隔离调用的进程无法保证流仍然对得上。超时是墙钟时间，由宿主调用 `pump` 的频率决定检测粒度。

### 单次调用撤权隔离

`hr-host` 的 `program.started` 和对应的 `Completed` 或 `CallIsolated` 回执携带 `data.program` 与 `data.call`，并按原轮次标记 `trigger` 和 `round`。不同部署可以使用相同的调用号，关联时要同时匹配程序版本。取消时 `data.reason` 与该轮的 `round.aborted` 原因一致。事件保留已有的 `data.report` 文本。部署、进程退出和迟到回复等报告不参与轮次配对。

普通 FIFO、CALL1 和 ROI 调用收到回复时都复核撤权。如果撤权先于宿主处理已经缓冲的答复，部署器报告一次 `CallIsolated` 并把该答复计为 `LateReply`，不会再报告 `Completed`。

| 操作 | 进程 | 其他调用 |
|---|---|---|
| `cancel(k, call)`：取消一个运行中的调用 | 不终止 | 不受影响 |
| 撤单项权限（如 HID） | 不终止 | 不受影响 |
| 共享版本上撤 RUN | 不终止 | 只隔离被撤 Trigger 的调用 |
| `bind_exclusive(k, call)` 后撤 RUN | 内核按私有 Job 句柄终止 | 无（独占） |
| `hard_stop(k, id)` | 终止，退出由后续 `pump` 确认 | 该版本在途调用失败 |

`Kernel::bind_exclusive(turn, worker)` 的首次绑定要求“这个工作进程只属于这一个 Trigger”：该修订只能被 `turn.source()` 这一个 slot 绑定、Turn 仍可执行、Trigger 仍持有 RUN 且尚未绑定；来源种类不限于 `Once`，只有单个 Trigger 绑定的 periodic/signal/external 实例同样可以由 OS Job 强停，因为撤 RUN 取消的在途调用全都属于它。**绑定之后**，同一独占修订、同一仍存活的 Trigger 槽位（仍持有 RUN 且 stop handle 仍在）的每次后续调用都识别为既有所有者，返回良性的 `AlreadyExists`：不再走 `stop.is_none()` 的首次绑定判定，也不再取消该轮；因此 periodic/exclusive_instance 可以连续多轮运行，首次绑定安装的私有 Job stop handle 仍是撤 RUN 时的终止开关。不同 Trigger/槽位、另一槽位共享修订、旧代际句柄或已撤 RUN 仍返回 `PermissionDenied`，不会为一个调用者杀共享进程。部署器对声明了 `target.exclusive_instance` 的轮次按出队时携带的配置快照自动绑定，在交付 ROI 句柄或请求行前确认成功或同一所有者已绑定。静态配置提前拒绝共享冲突。出队复核还检查其他 Trigger 已获准但仍在等旧轮结束的目标变更。已独占的版本每次出队都要确认所有者。若绑定失败，`next` 和 `next_with` 通过取消回调交回事件号。`next_from_host_checked` 同时返回版本和绑定错误，供 `ManagedHost` 与 `ManagedRunner` 按事件报告 `ProgramCancelled` 和 `RoundAborted`。该轮没有调用号或启动事件。`Kernel::bind_exclusive`、`Deployer::bind_exclusive` 与 `report` 的 `Report::Terminated { exit_code }` 是三个不同的层：前者绑定意图，中者记账，后者由 `pump` 在 `exited` 后确认。

`Deployer::next` / `next_with` 每次出队后 `last_event()` 给出该调用的宿主事件引用（未出队则为 `None`）。宿主据此把调用对应到自己的轮次，而不能假设出队顺序等于轮次创建顺序。

### 同一程序的不同排队策略

画面更新可配置 `target.policy = "latest"`，同时让另一条信号 Trigger 用 `ordered` 处理每个事件。两者可指向同一函数。latest 只替换同一 Trigger 代次、同为普通轮或同为 Grace 的待派发调用。已经交给工作进程的调用继续运行，撤权和超时仍然生效。要在旧轮运行时接收新事件，`schedule.max_inflight` 需要允许多轮在途。

被替换的调用不会写入工作进程。宿主按事件引用结算该轮，产生一次 `program.cancelled` 和一次 `round.aborted`。已经被 Managed 接管的待派发轮次也遵循相同规则。程序实例的独占约束不因 latest 而改变。

### 具名入口与并发回复

在单个 `programs.managed.submissions[]` 对象中声明 `entries`，该工作进程就使用 CALL1 协议。嵌入式宿主在提交前调用 `Deployer::with_call_protocol()`，再用 `Kernel::export` 声明入口。启动握手仍为 `ready`。以下字段放在同一个 submission 内。

```json
{
  "source": "worker.rs",
  "language": "rust",
  "trust": "trusted",
  "entries": [
    {"name":"predict","concurrency":2,"rights":["fire","run","renew","commit","view"]},
    {"name":"reset","exclusive":true,"rights":["fire","run","renew","commit"]}
  ]
}
```

入口表必须非空。宿主只导出表内函数，不再通过 Trigger 或输入块推断其它入口。每个具名入口声明权限上限，Trigger 仍须自己持有对应权利。跨程序调用另需该函数的调用授权。上述配置允许两个 predict 同时在途。reset 必须等所有在途调用结束，运行期间也阻止同实例的其它调用。独占入口不可绑定 parallel 策略。各入口共用实例的四个并发名额。实例内部并行处理和输出行的原子写入由程序负责。

请求行依次是 CALL1、十进制调用号、内核选定的函数名和原请求。只有嵌入式整程序调用使用 `-` 代替函数名。每个调用回复一整行，保留调用号、去掉函数名。例如下列两行请求可按相反顺序回复。

```text
CALL1 7 predict {"x":1}
CALL1 8 predict {"x":2}
CALL1 8 {"value":24}
CALL1 7 {"value":12}
```

ROI1、ROI2 原请求和票据回执放在 CALL1 外层头之后。不能省略回执或更改票据顺序。使用 FWD1 后，父调用仍等待子调用结束，工作进程不能再回复同一编号。缺失、未知、重复或格式错误的调用号导致该版本停止。已取消的调用仍须回复，迟到结果会被丢弃。超时和异常终止策略继续生效。编号只用于对应请求，不提供访问权。

回退时同时移除 entries 并切回旧版工作进程。缺省协议不发送函数名，按到达顺序配对。切换到显式表前请检查所有引用该程序的 Trigger、输入块和 worker 实现。

### Windows 跨进程 ROI

hr-host 配置项 `programs.managed.roi_protocol` 默认关闭。使用 API 的宿主在提交前为整个部署显式启用 `Deployer::with_roi_protocol()`。普通参数调用保持原协议。带帧调用要求受限的 FramePool 引用或 ProgramCtx 显式指定 ROI 的帧，缺少区域、授权、绑定或协议时拒绝，不能丢弃帧后照常调用。JSON 数字不能授予句柄。自定义编码器须保留 `ROI1 ` 行首且不得注入换行。

```text
ROI1 ticket handle x y width height sequence captured_us arguments
ROI1 ticket result
```

ProgramCtx 可用 `pin_frame(Some(roi))` 和 `call_with_frame`，或通过 `forward_frame` 缩小上游范围。接收端的 feed 和调用授权仍然有效。宿主只把目标区域从 RGBA 转成 BGRA。同一 Kernel 内的独立部署按同一个不可变帧对象和完全相同的物理区域复用只读映射，最多缓存 16 项且总计不超过 64 MiB。在途映射独立保留到回执或进程退出。

各进程仍要单独通过授权，获得各自的只读句柄和票据。首次交付需要复制及通道转换，命中缓存的其它进程无需再复制像素。相同帧号、相同时间戳或相同字节数都不能代替对象身份。映射失去回执后退出复用。帧发布器在 64 MiB 的裁剪缓存预算内保留当前精确匹配的 JPEG 解码结果，后续请求仍要检查场景、时效和区域。切换发布对象会清空解码缓存。不同的裁剪对象、不同的采集时刻或超出预算的请求仍可能需要独立复制。

使用 FramePool 的宿主也须遵循调用双方的 feed 范围。没有区域约束时保留整帧读取。仅声明一个小区域时，`Kernel::view_latest` 最多交付该区域。多块区域无法用单一视图表示时会拒绝隐式整帧读取，改用 `Kernel::frame_ref_roi` 显式选择某个 feed 内的区域。接收方的单个 feed 必须能完整覆盖委托区域，不能把多个区域的外接矩形当作已授权区域。委托接收本身无需 VIEW。

启用协议时，hr-host 汇总所有 Managed 程序的启动 feed，统一规划图块并共享一份异步预分配库存。最多 64 项，每项最多 64 MiB，总计最多 128 MiB。超预算的条目跳过，后续小区域仍可入选。缓存未命中才消耗同字节数的全新页面，取用后异步补充。动态修改的区域、缺货或预分配失败时仍可按实际大小分配。预分配不授予权限，不复用已交付的页面。嵌入式宿主可调用 `Deployer::set_roi_reserve` 更新库存。

第一行由宿主发送，按空格至多拆分为十段。十进制句柄只在目标进程有效。映射仅含指定矩形，按行紧排 BGRA，每像素四字节。Rust 工作进程可用宿主在提交校验后附加的 `crate::hrt_roi` 原始 Windows 接口。用 `FILE_MAP_READ` 映射，读取后先解除映射并关闭句柄，再按第二行格式依次回复。示例见 `managed_roi_round_trip`。撤权或取消会使调用方无法取得结果，不能收回对方已经读取的数据。回执依赖已审查的工作进程遵守关闭约定。票据不匹配会停止该版本。

### 多图块和主动转委托

`programs.managed.roi_tiles` 与 `programs.managed.roi_relay` 各自默认关闭，均需开启 `roi_protocol`。普通调用和只读单块仍用原协议。回退到旧工作进程前先关闭这两个选项。

开启多图块后，hr-host 根据启动时的 Managed feed 矩形建立 RoiPlan，并按图块准备库存。嵌入式宿主可通过 `Deployer::set_roi_plan` 更新计划。只选择与实际授权区域完全匹配的分区。无匹配、单块或超出计划容量时仍交付精确范围的 ROI1。每块独立只读，没有指向更大父图的句柄。下例为两块时的请求和回执，重复部分每块八个十进制字段。

```text
ROI2 2 ticketA handleA xA yA wA hA sequenceA capturedA ticketB handleB xB yB wB hB sequenceB capturedB arguments
ROI2 ticketA ticketB result
```

工作进程先解除所有映射并关闭句柄，再按原顺序回传完整票据列表。部分复制句柄失败或票据不匹配会停止该工作进程。授权拒绝只结束对应调用。

启用转委托时，受信工作进程可在 ROI1 或 ROI2 的回执中以 `FWD1` 代替直接结果。嵌入式宿主需使用 `with_roi_relay()` 并由 `ManagedRunner::pump` 驱动。以下示例把原区域内的一小块交给当前代的 T3。

```text
ROI2 ticketA ticketB FWD1 {"to":"T3","roi":[12,20,1,1],"args":42}
```

这是一次终结调用的转交，不能再用同一资源发起第二次转交。省略 roi 时保持现有范围。目标名称须包含实际代号，不能用旧代访问重建的 Trigger。宿主要求 SIGNAL、DELEGATE_FRAME、目标函数调用授权和接收 feed 范围检查。接收者无需 VIEW。ProgramCtx 的帧可转给线程函数或支持 ROI 的 Managed 函数，FramePool 引用只能转给支持 ROI 的 Managed 函数。宿主在等待子调用时保留父轮和看门狗，子调用的回复直接返回最初调用者。撤权、取消和超时会使在途委托失效。工作进程后续的独立回复不会误配到已经转交的轮次。

## 6. 回滚与回收

| 接口 | 作用 |
|---|---|
| `policy.keep_recent`（默认 1） | 除活跃版本外保留最近提交的多少个空闲版本 |
| `pin(id, true / false)` | 手工固定；固定版本不会被 `gc` 回收 |
| `gc(k) -> Vec<SubmissionId>` | 按保留策略回收，返回被回收的版本号 |
| `retire(k, id) -> bool` | 立即回收一个空闲版本，不受保留策略和固定影响 |

回收会失败该版本在内核队列里的排队调用、终止工作进程、删除 `v<id>` 和残留的 `tmp-<id>`。以下版本不会被 `gc` 回收：活跃版本、仍有在途调用的版本、仍在构建或重新启动的版本、已经不持有产物的版本。

被隔离的调用不持有内核轮次，只等一条迟到的回复，不阻塞排空和回收。

`Draining` 版本要等宿主继续调用 `next()`、观察到它的内核队列已空且没有在途调用之后才回到 `Ready`，才可能被回收。

## 7. 配额

运行配额针对每个工作进程：

| 配额 | 默认值 | 执行方式 |
|---|---|---|
| `Quota::cpu_time` | 600 s | `pump` 每 50 ms 读 Job 累计 CPU 时间 |
| `Quota::memory_bytes` | 1 GiB | Job 对象硬性上限；`pump` 每 50 ms 读峰值 |
| `Quota::output_bytes_per_call` | 1 MiB | 读线程读到超长行时立即判定 |
| `Quota::output_bytes_total` | 1 GiB | 读线程累计 |
| `Quota::on_exceed` | `Restart` | `Restart`：终止并重新启动同一版本；`Terminate`：终止并标记不健康 |

超限报告 `Report::QuotaExceeded { id, kind, action }`。输出超限后读线程停止读取，进程由处置动作终止。

## 8. 线程与调用位置

| 线程 | 职责 |
|---|---|
| `managed-build` | 写源码、编译、哈希、启动、握手；每个在途部署一个 |
| `managed-relaunch` | 复核哈希后重新启动已有产物 |
| `managed-read` | 阻塞读工作进程 stdout，按行回传，统计输出字节 |
| `managed-write` | 阻塞写工作进程 stdin |

读线程和写线程各自持有管道句柄的副本，部署器本身不读写管道。

- 内核线程上调用：`submit`、`switch`、`rollback`、`next`、`next_with`、`cancel`、`bind_exclusive`、`hard_stop`、`pump`、`gc`、`retire`、`pin`、`shutdown`。这些方法不做阻塞 I/O。
- 宿主工作线程上调用：`wait`（阻塞到版本离开 `Compiling` / `Starting`）。
- `Drop` 只释放进程和线程，不归还内核轮次。丢弃部署器前先在内核线程调用 `shutdown(k)`。

`pump` 返回自上次以来的全部 `Report`。`next` 的默认请求行是调用的 JSON 参数，普通轮次则是十进制事件号；`next_with` 允许宿主自定义请求行。

## 9. 测试

```powershell
cargo test --offline --all-features --test managed_lifecycle
```

**在 Windows 上，以下 reviewed Managed Windows worker 端到端用例现在默认运行，不带 `#[ignore]`，并由 `#[cfg(windows)]` 保证非 Windows 不编译/不启动 Windows worker：**
- `host_program`：`managed_roi_from_program_ctx`、`managed_roi_tiles_and_relay`（内部 loop forward/second_worker/no_grant/no_delegate/widen/swapped/revoke 七 modes）。
- `managed_lifecycle`：**该文件全部 29 条测试 = 3 条既有非 worker 测试（`submission_is_validated_before_anything_is_written`、`sha256_matches_known_vectors`、`failed_build_and_retirement_leave_foreign_directories_intact`）+ 3 条 F4A 已 promoted 的 reviewed worker tests（`managed_roi_round_trip`、`occupied_artifact_and_reused_staging_survive_cleanup`、`ready_reports_staging_cleanup_failure_while_successful`）+ 本轮新 promoted 的原 23 条编译/启动 trusted fixture 的旧 E2E（compile_timeout/failure/resource_limits/cancel、async deploy、retention、crash rollback/restart/tamper、watchdog、cancel/revoke、exclusive periodic binding、output/cpu/memory quota、queued calls、hang fallback、switch limits 等）= 29 条**；其中 **26 条是 `#[cfg(windows)]` 的 reviewed Windows worker tests，3 条是无 cfg 的非 worker 纯库测试**。Windows 默认 `cargo test --offline --all-features --test managed_lifecycle` 实际运行全部 29 条；**非 Windows 上实际被 `#[cfg(windows)]` 排除的是 26 条 worker tests（不 compile/不 launch），保留的正是上述 3 条无 cfg 的非 worker 纯库测试：`submission_is_validated_before_anything_is_written`、`sha256_matches_known_vectors`、`failed_build_and_retirement_leave_foreign_directories_intact`**。

默认 Windows 上 `cargo test --offline --all-features --test host_program` 与 `--test managed_lifecycle`（可加 `--release`）会实际编译并启动这些 reviewed worker；需要 `PATH` 中可用的 `rustc` 与正常可写的用户 `%TEMP%`/部署 root。**不需要外部 `icacls`、环境变量预置或 `--ignored`/`--include-ignored`**：正式 `Deployer`/受限编译路径会自动只对本次新建的一次性 staging 与 TrustedLowIntegrity fresh `v<id>` 设可继承 Low label（见上面的“Windows 受限编译目录的 Low mandatory label”及 F3 残余边界）；`native::compile_confined`/`prepare_staging` 对 caller 既有目录不降标签。

**风险披露（timing-sensitive 8条）：** `managed_lifecycle` 的 `compile_timeout_cleans_the_temporary_directory`、`compile_resource_limits_terminate_the_compiler`、`cancelled_build_cleans_the_temporary_directory`、`watchdog_isolates_only_the_timed_out_call`、`watchdog_restarts_a_hung_worker`、`hang_detection_falls_back_to_the_call_timeout`、`cpu_quota_restarts_the_worker`、`output_quota_terminates_or_restarts_the_worker` 依赖墙钟/调度/CPU或输出限额（测试内原本较宽松的 limits 保留不改）。共享机极端负载/慢CI下可能出现时间性flaky；应保持现有timeouts/limits并在Windows CI中显式运行，若出现失败保留原始日志并诊断，不要为通过而放宽断言/limits。

**范围披露：** 本轮把 `managed_lifecycle` 全部旧23条 trusted-fixture E2E 与既有6条（3条既有非worker测试 + 3条F4A已promoted worker tests）一起纳入默认 Windows（全29条）；默认全集 verified 后仍有 **34 条其他suite的既有 ignored**：`acceptance_strict` 12（Chrome等）、`host_process` 8、`isolation_untrusted` 12、`programs` 1、`w6_context` 1；它们保持原范围，不在本次提升/未宣称默认。非 Windows 被 cfg 的 worker E2E 不 compile/launch。

| 用例 | 覆盖 |
|---|---|
| `submission_is_validated_before_anything_is_written` | 提交校验拒绝；不可信拒绝及原因；拒绝时不写盘 |
| `sha256_matches_known_vectors` | SHA-256 标准向量、分块流式、文件哈希 |
| `compile_timeout_cleans_the_temporary_directory` | 编译超时；超时路径清理 |
| `compile_failure_cleans_the_temporary_directory` | 编译失败；失败路径清理 |
| `compile_resource_limits_terminate_the_compiler` | 输出目录配额、编译 CPU 上限 |
| `cancelled_build_cleans_the_temporary_directory` | 取消路径清理；在途部署数上限 |
| `async_deploy_keeps_old_version_serving_and_rolls_back` | 产物哈希一致；成功路径清理；新版本就绪前旧版本可用；切换；回滚 |
| `ready_reports_staging_cleanup_failure_while_successful` | 成功 Ready 后的暂存清理失败以 CleanupFailed 可观察（测试锁住暂存文件并断言 fresh staging/child Low）；实际编译并启动 reviewed Windows worker；Windows 默认运行（`#[cfg(windows)]`，无 `#[ignore]`） |
| `managed_roi_round_trip` | reviewed Windows worker ROI round-trip；Windows 默认运行（`#[cfg(windows)]`，无 `#[ignore]`） |
| `occupied_artifact_and_reused_staging_survive_cleanup` | 既有 artifact/staging 冲突下 foreign 目录保留，reviewed Windows worker；Windows 默认运行（`#[cfg(windows)]`，无 `#[ignore]`） |
| `retention_reclaims_unused_versions_unless_pinned` | 版本回收、手工固定、回滚跳过已回收版本 |
| `crash_rolls_back_to_the_previous_healthy_version` | 崩溃恢复：回滚 |
| `crash_restarts_the_version_and_tampered_artifacts_are_refused` | 崩溃恢复：重启；重新启动前复核哈希 |
| `watchdog_isolates_only_the_timed_out_call` | 看门狗超时只隔离该调用 |
| `watchdog_restarts_a_hung_worker` | 挂死检测与重启 |
| `cancelling_one_call_keeps_the_shared_service` | 单次调用取消不影响其他调用 |
| `revoking_run_terminates_an_exclusive_worker` | 撤 RUN 终止独占进程并确认退出 |
| `output_quota_terminates_or_restarts_the_worker` | 输出配额与两种处置 |
| `cpu_quota_restarts_the_worker` | CPU 配额 |
| `memory_quota_denies_an_oversized_allocation` | 内存配额由 Job 对象执行 |
| `queued_calls_fail_when_a_crash_rolls_back` | 崩溃回滚后排队调用被失败、slot 可退役、丢弃计数 |
| `queued_calls_fail_on_hard_stop_and_reclaim` | 硬停和回收时排队调用被失败 |
| `isolated_call_without_reply_does_not_block_reclaim` | 永不回复的隔离调用不阻塞回收 |
| `hang_detection_falls_back_to_the_call_timeout` | `hang_grace = None` 时的挂死兜底 |
| `switch_rejects_a_trigger_above_the_target_limits` | 切换按新版本权限复核 Trigger |

夹具来自 `kernel/examples/workers/`（`threshold.rs`、`threshold.cpp`、`noncooperative.rs`）。样例没有覆盖的行为（版本标记、崩溃、慢回复、超长回复、空转、申请大块内存、编译失败）使用测试文件内联的受信源码。

## 10. 已知限制

- 不可信源码的隔离编译和运行隔离没有实现，`Untrusted` 一律拒绝。
- 工作进程使用一行请求、一行回复。缺省协议要求按序回复，CALL1 支持乱序回复。
- 被取消或被隔离的调用，工作进程仍须回复一行，以便部署器回收跟踪状态。不回复的进程由挂死检测重启。
- 声明检查是词法级的，复杂写法可能漏判。
- 切换只移动整程序目标。Trigger 绑定到具名入口时切换被拒绝，需要宿主先改绑。
- 权限复核只覆盖 Trigger 自身的权限位和准入；版本之间 `concurrency`、`pending_per_trigger` 的差异由各版本自己的 `Limits` 表达。
- 编译器取自 `PATH`，没有固定路径，也没有校验编译器本身的哈希。
- 回收后内核里该版本的程序记录仍然存在，只是不再使用。
- 配额采样和看门狗都依赖宿主按时调用 `pump`。
- 没有接入浏览器宿主里的 worker。

## 11. D6-0A 安全事实与批准骨架（仅类型/纯策略，不启用 untrusted）

Round114 D6-0A 新增、Round115 按独立安全审 B1–B4 硬化的 `kernel/src/managed/sandbox.rs`（公开模块路径 `hyperreactor_kernel::managed::sandbox`），按 Round113 威胁模型把“不可伪造的证明”先落到类型和纯判定上。**它没有接入任何执行路径，也没有新能力被启用。**

### 11.1 边界与保证

- `SandboxFacts` 是不可变测量快照，字段私有、无公开构造、无 serde 实现；预期沙箱谓词要求 AppContainer、低完整性 RID 4096、非提升、零启用特权、AppContainer SID、无 capability SID、六个 HARDENED mitigation 位（image_load/strict_handle/extension_point/font/dynamic_code/dep）以及单进程 Job / kill-on-close 两项证明。任一缺失都是事实不匹配，不能降级为 `TrustedLowIntegrity`。Round115 不再用字符串前缀冒充 SID 校验：严格解析 `S-1-<十进制 authority>-<十进制 subauthority>...`（仅 ASCII 数字、无符号/空段/内嵌空白；authority ≤ 2^48−1、subauthority ≤ u32::MAX 且至多 15 个），仅允许外围空白和十进制前导零规范化并存储 canonical 串；AppContainer 需 revision=1、authority=15、sub 至少 [2,1,...]，enabled/inactive group 均逐个解析并规范化，enabled capability 以 authority=15/sub[0]=3 的解析结果判定而非子串；`checked()` 与每次 `expect_hardened()` 重查均拒绝畸形 inactive group（inactive capability 本身不授予能力）。畸形或错误 authority/RID 均拒。
- `SandboxAttestation`（别名 `Attestation`）字段私有，绑定完整 `CandidateProvenance` 摘要、候选 id、源码/产物/工具链/策略摘要、`ExecutionDomain::SandboxedAppContainer`、测量事实/观测时间以及绝对 `[issued_us, expires_us)`。Round115 引入不透明 host-only `SandboxObservation`（私有字段、无公开构造/serde）作为未来 attestation 铸造的唯一事实来源参数；候选不能自报 facts。观察时间不得晚于签发时间。**未闭合 B2 残余**：当前只检查 observation_us ≤ issued_us，没有 observation 最大年龄/代次策略，旧的合法 observation 仍可被假设存在的未来铸造入口重新签新 issued；未来 live 必须独立限制观察年龄/epoch、时钟可信度并禁止重放旧观察。D6-0A 没有生产构造器/证明铸造入口；只有模块内测试夹具可模拟未来 OS 测量/已验证启动器，策略仍会重新检查事实与 domain。任何“已有 AppContainer 枚举值”本身不等于有效 attestation。
- `ApprovalStamp` 字段私有、无公开构造、无 serde、不可 Clone/Copy；只能经不透明 `OperatorAuthority` 的 `issue_approval` 铸造。批准绑定完整候选摘要、源码/产物/工具链/策略摘要、未来沙箱 domain、批准人以及绝对有效期，不能批准 legacy reviewed 路径。D6-0A 的 `OperatorAuthority` 同样无公开构造；保留的 Host 操作者入口仅为 crate-private 且本轮仅测试编译，不进入 JSON/tool/tg/worker/TASK 协议。
- 批准可由签发操作者通过 `OperatorAuthority::revoke(&ApprovalStamp)` 单调撤销（幂等，二次返回 false，无复活/解除撤销），并带唯一 stamp id 与单调 `revocation_epoch`（0→1）；有效性迟于策略、过期、尚未生效或超最大年龄即拒。每次策略决定不修改证明本体。
- `CandidateProvenance` 是公开的**未信任声明**，不是 proof：来源 Model/Operator、源码/产物/工具链/评测摘要、语言、字节数、创建时间、策略摘要等变动都会改变 canonical digest，使已有 attestation 或 approval 的绑定失效。来源为 Model 的候选即使带未来证明也不能在 `TrustLevel::Trusted` 分支自称 reviewed；它只能在显式未来策略下走 untrusted 分支。
- `SandboxPolicy::default()` 对 untrusted 绝对拒绝（`UntrustedDisabled`），即使递上结构完整、尚未过期的证明也拒绝。`future_attested_sandbox(...)` 是显式未来配置，仍只在 `Runtime::AppContainer` 且所有事实/domain/policy 摘要/artifact 绑定/新鲜度/撤销检查全部通过时返回 `AllowFutureAttestedSandbox`；`Runtime::TrustedLowIntegrity` 的 untrusted 永远 `SandboxClassUnsupported`。Round115 r2 的 `PolicyDecision` 是**opaque struct（私有 `kind` 字段、私有 allow variant、无 Clone/Copy）**，`DecisionLease` 字段私有且无 Clone/Copy，`PolicySeal` 私有且无 Clone/Copy；外部 safe Rust 不能构造、解构、clone 或 copy 已有 allow/seal/lease 来重建另一个 domain 的 allow（compile-fail 反例覆盖 literal 私有字段、Clone、Copy）。`is_allowed()` 与 `is_reviewed_live_allow()` **仅对 reviewed 为 true**，未来分支仅 `is_future_attested_only()`，lease 绑定 `{domain, stamp_id, approval_epoch}`；任何外部 `AllowFutureAttestedSandbox => 可执行` 用法禁止。此“不可外部构造”声明仅针对 safe Rust；trusted host 内部仍可调用纯 `evaluate(Trusted, Operator origin)` 得 reviewed allow，且 reviewed allow 不代表执行授权。
- `UntrustedLimits` 只作为未来配额配置并进入策略摘要（默认 64KiB 源码、250ms wall、100ms CPU、128MiB 内存、64KiB/16MiB 输出、并发 1、restarts 0）；D6-0A **不执行/不强制**这些限制，只让无效上限/零槽 default-deny。

### 11.2 未启用与残余

- `Deployer::submit(..., TrustLevel::Untrusted)` 仍在任何候选/运行时检查之前返回 `Reject::UntrustedSource`，未改动、未弱化；旧 Trusted / TrustedLowIntegrity / AppContainer-reviewed 部署流程不变。
- 没有第二个 live 策略消费点；没有把 `SandboxPolicy`、`ApprovalStamp` 或 `SandboxAttestation` 接入 `Deployer::new/submit/switch/rollback`、`IsolatedWorker` 启动、`Kernel` 权限或任何模型工具。因此 D6-0A 不新增 untrusted native 编译/运行、不开放 predictor/guard/live 路径。
- 未实现 D6-0B/C 及以后（D6 自身）：真实启动后 token/mitigation/job facts 的 OS 采集与强制、只读 artifact/独立 scratch 硬化、AppContainer 编译 cell/固定工具链、独立评估与候选账本、外部操作者审批控制面及持久撤销/审计、实际并发槽调度与资源强制、任何端到端 untrusted 执行。当前类型只提供后续独立复核片的最小安全词汇；不能据此宣称 D6 完成或 untrusted 已可批准运行。注：G-Isolation-2 S1 已在既有 `IsolatedWorker::launch_*` 启动路径加入真实 OS facts 终检（见 §12）；这些观察只用于该次挂起启动的通过/终止判定，不构造 `SandboxObservation`/attestation、不接入本节 D6 策略、也不启用 untrusted。
- 本片仅单元测试/静态类型与纯策略验证，不执行真实 worker/HTTP/网络，也不触碰既有 `managed_lifecycle` live E2E 范围；对抗测试覆盖 JSON 无法构造的私有字段/无 serde 设计、默认拒、模型自称 trusted、事实逐项失败、证据/域/产物/策略不匹配、新鲜度精确边界、撤销与幂等、缺证明和未来允许的正面控制。
### 11.3 Round115 硬化与未来 live 必须仍处理的闸门

- **B1 决策不可长期复用 / 撤销 TOCTOU（纯 helper，非 live 闭合）**：`evaluate` 返回的未来 decision 不是可保存的许可证。`DecisionLease` 绑定该次 `ApprovalStamp` 的 id 与撤销 epoch；`PolicyDecision::recheck_future_attested(policy, candidate, attestation, approval, now_us)` 重新执行完整纯策略并核对同一批准身份/epoch。evaluate 后 revoke 会使 lease 失效、recheck 返回 `ApprovalRevoked`；换一张重新批准票不会复活旧 decision（`DecisionStale`）；过期、策略/候选/artifact 改动均拒。**这只是时间点重查 helper，不消除 TOCTOU**：未来任何 launch/commit 消费点必须在最终启动/提交的同一受信串行段按撤销锁/epoch 再做当前检查，并在 revoke 时取消在途/待准入工作；不能缓存一次 allow 后长期使用，也不能把 `recheck` 的 Ok 视为跨调用许可证。D6-0A 没有任何消费者。
- **B2 可信来源仍未接入（未闭合）**：`SandboxObservation` 只能由模块内/未来受信 OS 测量代码构造，候选/JSON 不能传 facts；但 `TrustLevel`、`CandidateOrigin`、`CandidateProvenance` 仍是纯策略的显式调用者参数，`now_us` 也仍显式传入。观察时间仅做“不得晚于 issued”的倒退检查，**无 observation 最大年龄/epoch 绑定**，旧 observation 理论上可被重新签新 attestation。未来 Host 必须从真实 OS token/mitigation/Job 观察、可信操作者/评审来源记录和单调可信时钟取值，并自行强制观察年龄/重放与 attribution；不能接受模型工具/tg/worker 自报；不得把 D6-0A 的测试 fixture 当成已实现的测量控制面。
- **B3 SID**：r2 完整解析/规范化、malformed/wrong authority/RID/overflow negatives 与 `checked()`/`expect_hardened()` 对 enabled/inactive groups 的重查均已加入；未来 OS 适配层仍需把真实 `TokenFacts`/capability 查询接入 `SandboxObservation` 生产构造并独立验证 AppContainer SID 形态/Windows 版本兼容；D6-0A 没有实际调用 Windows API。
- **B4 判定值（r2 修正）**：Round115 r1 的 sealed enum + Clone/Copy 可被外部从已有 allow 复制 seal/lease 后改 domain 重建，独立静态审发现并驳回；r2 改为真正 opaque struct、allow variant/字段全私有、seal/lease/decision 均无 Clone/Copy，compile-fail 覆盖字段、Clone、Copy 与解构重建，并增加 `recheck_future_attested` 的原 decision/domain/lease 绑定。`is_allowed()` 只表示 reviewed live allow，未来分支必须显式检查 `is_future_attested_only()` 并执行最终 gate；pure `evaluate(Trusted, Operator-origin)` 仍可产生 reviewed decision，不代表生产执行许可，也没有任何生产 consumer。此项只关闭 safe-Rust 外部伪造 API 的漏洞，不关闭 B1/B2/B5。
- **B5 仍未实现**：真实 sandbox 编译/运行、OS facts 采集、operator 审批控制面、持久撤销审计、并发槽/资源强制、取消在途等 enforcement 均为后续独立切片；本轮不启用任何 untrusted 路径，旧 `Deployer::submit` Untrusted 拒绝与现有 reviewed 流程不变。


## 12. AppContainer 启动事实终检（G-Isolation-2 S1）

Round4 G-Isolation-2 S1 在 `IsolatedWorker::launch_impl` 的 `ResumeThread` 之前，把原先只信 `TokenFacts.app_container` 的启动检查替换为集中式终检。实现位于 `kernel/src/isolation.rs` 的 `observe_launch_facts` 与 `kernel/src/isolation/launch_facts.rs` 的纯谓词 `verify_launch_facts`。这只加固已有的受信启动路径：`TrustLevel::Untrusted` 仍无条件 `Reject::UntrustedSource`，不改任何准入、权限位、默认运行策略或用工具链 PATH（另一切片负责）。

### 12.1 真实事实来自当前挂起进程与 Job 句柄

`observe_launch_facts(process, job)` 只使用本次启动刚创建且拥有所有权的句柄：

| 事实 | 采集 API |
|---|---|
| 主令牌：AppContainer 标志、AppContainer SID、完整性 RID、提升、启用/非启用组、特权名与启用态、capability 列表 | `OpenProcessToken(process, TOKEN_QUERY)` 后逐项 `GetTokenInformation`（`TokenIsAppContainer`、`TokenAppContainerSid`、`TokenIntegrityLevel`、`TokenElevation`、`TokenGroups`、`TokenPrivileges` + `LookupPrivilegeNameW`、`TokenCapabilities`） |
| mitigation 实际位 | 对同一进程 `GetProcessMitigationPolicy` 的 image_load/strict_handle/extension_point/font/dynamic_code/system_call_disable/child_process 与 `GetProcessDEPPolicy` |
| Job 成员、限额、活跃进程数 | `IsProcessInJob(process, job)`、`QueryInformationJobObject(job, JobObjectExtendedLimitInformation)`、`QueryInformationJobObject(job, JobObjectBasicAccountingInformation)` |

查询、解析或名称解析失败都返回错误（不把失败默认为 `false`/`0`/空列表）；截断的组/特权/capability 缓冲区同样报错。没有任何调用者传入或 worker 自报的 facts 能进入该谓词。

### 12.2 通过谓词（按首个失败字段返回原因）

- 令牌类型：`AppContainer` 必须 `app_container == true`；`TrustedLowIntegrity` 必须不是 AppContainer 令牌。
- 完整性：两种 profile 都要求 RID **精确等于 4096**（`0x1000`），低于或高于 Low 都拒绝，不再把“≤4096”当作同义。
- AppContainer 专属：`app_container_sid` 必须与本次 `SECURITY_CAPABILITIES` 使用的容器 SID 字符串**精确相等**（缺失或为空也拒）；`elevated == false`，且启用组中不得包含一组**已知高权 BUILTIN/域组**（定向拒绝名单，不是完整组白名单）：`S-1-5-32-544` Administrators、`S-1-5-32-548` Account Operators、`S-1-5-32-549` Server Operators、`S-1-5-32-550` Print Operators、`S-1-5-32-551` Backup Operators、`S-1-5-32-552` Replicator；以及任意域 `S-1-5-21-<3 段域标识>-<RID>` 的 RID 512 Domain Admins、518 Schema Admins、519 Enterprise Admins、520 Group Policy Creator Owners、521 Read-only Domain Controllers、522 Cloneable Domain Controllers、526 Key Admins、527 Enterprise Key Admins、498 Enterprise Read-only Domain Controllers、516 Domain Controllers（按数值解析 SID，不是字符串前缀；未列入的普通组如 Users `S-1-5-32-545`、Domain Users RID 513、Everyone 不被本检查拒绝）。这是已核实的已知高权组定向拒绝，不是“全部非特权组”的完整白名单；未来高权组需按可靠 SID 规则补充——两者与 elevated 是独立硬检查；实测在提升管理员宿主（High/12288、elevated=true）上创建的 AppContainer worker 同时报 `TokenElevation=1`、`TokenElevationType=Full(2)`、`TokenIsRestricted=0` 且 `S-1-5-32-544` 在启用组中，因此不能把 AppContainer 的 `TokenElevation=1` 解释为“无 admin”而放宽检查；`TokenCapabilities` 为空且 `TokenGroups` 中没有启用的 capability SID（authority=15、首 subauthority=3，按数值解析判定；未启用/deny-only 的 capability 组不授权，沿用 D6 口径）；特权逐项必须在实测基线白名单内：`SeChangeNotifyPrivilege` 为启用、`SeIncreaseWorkingSetPrivilege` 为禁用，任何其他特权或二者启用态改变都拒。同时要求 `TokenPrivileges` 报告的计数等于成功解析出的特权条目数，避免名称解析遗漏使白名单检查不完整。白名单来自 Windows 11 build 26300 ARM64 的 `app_container_denies_every_escape` 实测基线（2 项、1 项启用）；换系统/版本若出现不同默认特权，只能先复核基线再改白名单，不能跳过检查。
- mitigation：**请求的硬化必须生效，额外硬化不算降级**。请求 `image_load` / `strict_handle` / `extension_point` / `font` 时要求对应 bit `0x1` 为 1（同策略额外硬化位允许；不请求时不要求该位为 0）；请求 `no_dynamic_code` 时要求 `dynamic_code & 0x7 == 0x1`（`0x2 AllowThreadOptOut`、`0x4 AllowRemoteDowngrade` 是放松位，置位即拒；不请求时不作要求）。AppContainer 还要求 `system_call_disable == 0`、`child_process == 0`，且 `dep & 0x1 == 1`。**不是整字面相等**：真实实测 HARDENED 为 `image_load=1, strict_handle=3, extension_point=1, font=1, dynamic_code=1, system_call_disable=0, child_process=0, dep=3`；NONE 仍报 `strict_handle=3`（系统默认硬化），其余为 0、dep=3；low-integrity BASELINE 为 `image_load=1, strict_handle=3, extension_point=1, font=1, dynamic_code=0, ... dep=3`。因此 `strict_handle=3`（RaiseException + HandleExceptionsPermanentlyEnabled）与 `dep=3`（DEP + ATL thunk emulation disabled）不能当作不匹配，精确要求整 flags 会误拒真实 worker。这只校验“请求的硬化真的生效且 dynamic_code 未被放松”，不新增 mitigation 策略。
- Job：`IsProcessInJob` 必须报告成员；`LimitFlags` 必须精确等于 `KILL_ON_JOB_CLOSE | ACTIVE_PROCESS` 加上本次请求的 `JOB_MEMORY`（有 `memory` 时）与 `PROCESS_TIME`（有 `cpu_time` 时），不接受 `BREAKAWAY_OK` 等额外标志；`ActiveProcessLimit == 1`；请求了内存时 `JobMemoryLimit` 必须等于请求字节数；请求了 CPU 时 `PerProcessUserTimeLimit` 必须等于按 100 ns 取整后的请求值；`ActiveProcesses == 1`（此刻只应有那个挂起 worker）。

### 12.3 失败处理与不可降级

任一查询/解析失败或谓词返回不匹配时，launch 不会调用 `ResumeThread`：先显式 `TerminateProcess` 并 `WaitForSingleObject` 等待（错误时仍由 `Suspended` 的 `Drop` 再次终止并等待兜底），随后返回 `LaunchError`。`LaunchError.step` 按类别为 `verify-app-container-token`、`verify-low-integrity-token`、`verify-integrity-level`、`verify-app-container-sid`、`verify-elevation`、`verify-admin-group`、`verify-capabilities`、`verify-privileges`、`verify-mitigations`、`verify-job`（显式终止本身失败时为 `verify-terminate-worker`），`detail` 写明期望与实际；没有低完整性或普通令牌 fallback，也不重试降级。

### 12.4 测试证据与未覆盖边界

- 合成单测（`kernel/src/isolation/launch_facts.rs`，`cargo test --offline --lib launch_facts`）覆盖：AppContainer 正例（默认、带内存+CPU、`Mitigations::NONE` 含实测默认 strict_handle=3、真实观测到的额外硬化位 strict_handle=3/dep=3）、TrustedLowIntegrity 正例；非 AppContainer 令牌、Low 以外的 RID、错误/缺失 SID、缺失期望 SID、非空 capabilities、启用 capability 组、额外特权（启用或禁用）、白名单特权启用态改变、特权计数与解析数不一致、启用 Administrators 组（即使 elevated=false）、其它已知高权启用组（reviewer 5 组 551/549/548/550/域 RID 512；以及 552、518/519 等域高权组）逐项拒、普通 Users/Domain Users/Everyone 允许、每个请求 mitigation 缺位（含 DEP/system_call_disable/child_process）、dynamic_code 放松位 3/5/7、未请求时额外硬化位被接受（NONE+strict_handle=3/image_load=1/dynamic_code=1 正例）、Job 非成员、缺少 kill-on-close、出现 BREAKAWAY_OK、ActiveProcessLimit 非 1、内存/CPU 限额缺失或不等、活跃进程数非 1，以及 `step` 映射。它们只证明纯谓词，不是 Windows OS 事实已正确采集的正向验收。
- 与 D6-0A 的边界：D6 纯策略仍要求零启用特权（`SandboxFacts` 的 `privileges == 0`）；S1 只按实测 AppContainer 基线白名单允许 `SeChangeNotifyPrivilege` 启用并拒绝其他特权。本轮不修改 D6 谓词/测试，不把 S1 的观察接入 `SandboxObservation`/attestation，也不据此放宽 D6。
- 真实 Windows 正向/负向验收**尚未完成**：需要用新实现实际启动既有受信 AppContainer worker 并 round_trip（含内存/CPU 配额与 `Mitigations::NONE` 的旧用例），确认所有真实令牌/组/特权名/mitigation/Job 字段与白名单一致；再在测试注入点改变请求/期望证明不匹配时 worker 未 resume、进程终止且无 fallback。当前不能以合成单测或文档宣称真实环境已通过。另有 ignored 真实令牌 smoke `isolation_untrusted::app_container_fact_check_accepts_a_real_token`：用预编译系统二进制避免依赖工具链链接；正向验收要求**非提升宿主令牌**。本机实测（`impl-isolation-s1-09` 日志）：提升管理员宿主（父令牌 High/12288、elevated=true、administrators=true）下 AppContainer worker 报 integrity=4096、app_container=true、SID 正常、elevated=true、TokenElevationType=Full(2)、TokenIsRestricted=0、启用组含 S-1-5-32-544、特权白名单两项、capabilities=[]；HARDENED mitigation 实际值见上；NONE 也报 strict_handle=3（`impl-isolation-s1-13` 日志）；Job member=true、limit_flags=0x2008、ActiveProcessLimit=1、ActiveProcesses=1。S1 按 `verify-elevation` fail-closed 终止（未声称已跑非提升宿主正例）。另一方面 `trusted_low_integrity_fact_check_accepts_prebuilt_binary` 真实低完整性 smoke 已实际启动通过（integrity=4096、app_container=false、特权 1 项 SeChangeNotify、BASELINE mitigation 上述值、Job member/flags/active 正确；`impl-isolation-s1-12` 日志）。这只是 TrustedLowIntegrity 真实正例，不是 AppContainer 正验。
- 残余边界：终检是 `ResumeThread` 前的时间点检查，不持续复查运行中 worker；没有枚举该进程可能同时所属的其他嵌套 Job（只证明它属于本次创建的 Job 且该 Job 的限额/成员正确）；`TokenGroups` 中的未启用 capability 组不授予访问，但若策略要求连未启用 capability 组也拒绝，需要另行收紧并重新对齐 D6；不把本轮观察接入 D6 `SandboxObservation`/attestation；未验证其他 Windows 版本/架构的默认特权与 mitigation 报告是否与实测基线一致；未做真实环境负例注入前，仍不能宣称 G-Isolation-2 的严格运行隔离验收完成，untrusted 继续硬拒。
