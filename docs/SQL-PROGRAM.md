# 动态 SQL Program（T-SQL）

本文说明 `kernel/src/history.rs` 里的 `SqlRegistry`：SQL Program 在运行时受控注册、来源可变、带版本门槛、每个查询隔离调度、积压与失败可恢复。实现与本文逐条对应，测试在 `kernel/tests/sql_program.rs`（需要 `sqlite` 特性）。第 13 节说明另一条路径 `kernel/src/sql_source.rs`：为 `sql` 输入块生产文本，并对结果做带去重的变化检测，测试在 `kernel/tests/sql_source.rs`。第 14 节记录 Host 阶段 1 的 Host-owned 只读窗口接线及其未完成边界。

`history::SqlProgram` 与 `Resident::bind_sql` 的行为没有改动，见第 11 节。

## 1. 宿主循环

```rust
let mut reg = SqlRegistry::with_acl(&kernel, |who, target, access| host_acl(who, target, access));

// 提交路径：只记录，不跑查询，不等待磁盘
let cp = kernel.commit_branch(&mut turn, delta)?;   // 来源 Trigger 成功提交
writer.enqueue(cp.clone())?;                         // 异步归档
reg.observe(&cp);

// 调度点
writer.wait_visible()?;                              // 可选：严格读己之写
reg.run_due(&kernel, &writer, now);                  // 应用已确认可见的提交，每个 Program 一次查询
for t in reg.signal(&mut kernel, &sender, now, route, admit) {
    turns.push(t);                                   // 宿主负责 finish 或 fail
}

// 组装请求时（responses_request 的 resolve 闭包）
reg.sample(&kernel, id, turn.source(), feed)
```

`SqlRegistry` 不借用内核：注册表只记内核编号，需要内核状态的方法都接收 `&Kernel` 或 `&mut Kernel`。

## 2. 注册接口

```rust
pub fn register(
    &mut self,
    source: TriggerRef,          // 来源 Trigger
    query: &str,                 // 受限只读 SQL
    window: u32,                 // 窗口：最近几次提交
    min_version: u64,            // 消费者要求的最低提交版本
    consumers: &[Consumer],      // 获权消费者
    owner: Owner,                // 注册的拥有者（调用者）
) -> Result<SqlId, Reject>;

pub fn revoke(&mut self, id: SqlId) -> bool;                                  // 宿主入口
pub fn revoke_as(&mut self, owner: Owner, id: SqlId) -> Result<(), Reject>;   // 拥有者或宿主
pub fn rebind(&mut self, owner: Owner, id: SqlId, source: TriggerRef) -> Result<(), Reject>;
```

构造：`SqlRegistry::new(&kernel)`（非宿主调用者一律拒绝）、`with_acl(&kernel, acl)`、`with_limits(&kernel, acl, limits)`。

类型：

| 类型 | 含义 |
|---|---|
| `TriggerRef` | 对 Trigger 的引用。`exact(h)` 钉住 `h` 这一代；`following(h)` 跟随 `h` 所在槽位当前的代际。`handle()` 返回建引用时看到的代际，`resolve(&kernel)` 返回当前存活代际（另一个内核、空槽、已消失的代际返回 `None`） |
| `Owner` | `Host`（可信宿主，授权根）或 `Trigger(Handle)`（某个 Trigger 代的调用者） |
| `Consumer` | 一个获权消费者：`trigger: TriggerRef`、`feed: Option<u32>`（结果注入的文本 Feed）、`signal: bool`（结果变化时经内核信号唤醒）。构造器 `Consumer::signal` / `text` / `both` |
| `SqlId` | 注册编号，单调递增、从不复用 |
| `Reject` | 拒绝原因，见下表 |

注册按下面的顺序检查，全部通过才分配编号并写入记录；任何一项失败都**不产生记录，也不消耗编号**：

| 检查 | 拒绝 |
|---|---|
| `owner`、来源、每个消费者的引用都属于本内核 | `Invalid` |
| 存活注册数小于 `limits.programs` | `Limit` |
| `window` 在 `1..=limits.window_max`，`query` 不超过 `limits.sql_bytes` | `Limit` |
| 消费者数不超过 `limits.consumers` | `Limit` |
| 查询非空；消费者非空；每个消费者至少声明一种投递方式；同一 Trigger 不重复 | `Invalid` |
| 调用者对来源 Trigger 有读权 | `SourceUnreadable` |
| 调用者对每个消费者 Trigger 有它声明的方式对应的权利（信号权 / 文本注入权） | `ConsumerDenied` |
| 查询是受限只读 SELECT，且在空窗口上能成功执行（沿用 `limited_select`：只读、授权回调、函数白名单、步数与行数上限） | `Query(原因)`；空窗口结果超输出上限时为 `Limit` |

通过后保存空窗口的查询结果作为基线，版本为 `(generation, 0)`，并视为已向每个消费者发布过。

## 3. 权限

注册表自身不存授权记录，授权由宿主提供：

```rust
pub type Acl = Arc<dyn Fn(Handle /*owner*/, Handle /*target*/, Access) -> bool + Send + Sync>;
pub enum Access { Read, Signal, Text }
```

- `Read`：读来源 Trigger 的提交增量。
- `Signal`：经内核信号路径唤醒消费者 Trigger。
- `Text`：把结果作为文本注入消费者 Trigger 的提示。

规则：

- `Owner::Host` 不受 ACL 约束。`SqlRegistry::new` 的默认 ACL 对所有非宿主调用者返回 `false`。
- 一个消费者声明了信号，就必须有信号权；声明了文本注入，就必须有文本注入权。声明了没有的方式会被拒绝。
- 注册只做策略与静态校验，不查询内核。Trigger 是否存活、消费者是不是 `Source::Signal`、Feed 是否存在、调用者是否持有内核 `SIGNAL` 位，都在使用时由内核复查（不变量 I6）。

使用时的复查：

| 时点 | 复查 |
|---|---|
| `observe`（提交路径） | 拥有者对这次提交的来源代际仍有读权，否则不记入该 Program |
| `run_due`（调度点） | 拥有者对来源当前代际仍有读权，否则不摄入、不查询 |
| `read` / `sample` | 读者是登记了同一 `feed` 的消费者（按消费者引用当前代际解析）、Feed 是该 Trigger 的文本 Feed、拥有者仍持有文本注入权、拥有者对来源当前代际仍有读权 |
| `signal` | 拥有者对来源当前代际仍有读权、拥有者仍持有信号权；随后 `Kernel::signal` 复查调用者的 `SIGNAL` 位、可执行性、深度、消费者必须是信号来源、路由回调、准入 |
| `rebind` | 拥有者对新的来源 Trigger 有读权 |

来源读权被收回（或槽位被另一个拥有者读不到的 Trigger 复用）时，Program 进入 `SqlState::Suspended`：

- 不再摄入新提交，已记录但未应用的提交留在队列里；不跑查询，不发信号。
- `read` 返回 `SqlRead::Denied`，`sample` 返回 `None`，旧结果不再对外提供。
- `SqlStatus::suspended_reason` 写明原因（`source read right withdrawn`，或 `source generation N is not readable by its owner`）。
- 读权恢复后，下一次 `observe` 或 `run_due` 继续：队列里的提交按顺序应用，查询照常。

## 4. 版本门槛

```rust
pub struct SqlVersion { pub generation: u64, pub revision: u64 }
```

- `revision` 是当前来源代际里已进入窗口的提交序号，从 1 开始连续编号；`generation` 是来源 Trigger 的代际。不同代际的版本不可比较。
- `min_version` 是注册时写下的、消费者要求的最低 `revision`。
- 结果版本低于 `min_version` 时，`read` 返回 `SqlRead::VersionInsufficient { have, need }`，`sample` 返回 `None`，`signal` 不发信号。旧值不会顶替。
- 每次查询成功，结果的版本就是这次查询所覆盖的最新提交。

来源变化：

| 情况 | 行为 |
|---|---|
| 来源槽位换了新代际（`following`） | 已发布的结果立即视为过期：到下一次 `run_due` 之前，`read` 返回 `VersionInsufficient { have: 0, need: max(min_version, 1) }`，`sample` 返回 `None`，`signal` 不发。`run_due` 发现换代后清空窗口、丢弃旧代际的待应用提交、`revision` 从 0 重新计数、以空窗口结果作为新基线。新代际不可读则暂停 |
| 来源槽位空缺（`following`） | 旧代际已结束，结果同样视为过期；Program 等待下一代际 |
| `rebind` 到另一个来源 | 立即清空窗口并重新计数，基线在 `rebind` 时重算 |
| 来源被钉住的代际消失（`exact`） | 消失后 `read` 视为过期；`run_due` 将 Program 停用，原因写明代际已消失 |
| 来源只改了上下文锚点（`retarget_prompt`） | 代际不变，查询照常跟随 |

过期检查在每次对外提供时进行（`read`、`sample`、`signal` 都对照内核里的当前代际），所以换代到下一次调度点之间没有可读到旧值的窗口。

`SqlRead` 的取值：`Ready { text, version }`、`VersionInsufficient { have, need }`、`Disabled { reason }`、`Pending`（当前代际还没有结果）、`Denied`（不是登记的文本消费者、Feed 不符、权利已收回，或 Program 已暂停）、`Unknown`（没有这条注册）。

## 5. 调度与预算

**提交路径** `observe(&Arc<CachePoint>)`：把一次成功提交记入每个跟随其来源的 Program 的待应用队列。不跑查询、不等待磁盘。来源匹配按槽位（`following`）或精确句柄（`exact`）。

**调度点** `run_due(&Kernel, &Writer, now) -> Vec<SqlId>`：

1. 解析来源当前代际，复查来源读权，处理换代（见第 3、4 节）。
2. 丢弃不属于当前代际的待应用提交。
3. 按提交顺序应用归档已确认可见的提交（见第 8 节）。
4. 窗口有变化时执行一次查询。
5. 返回本次成功重算结果的 Program 编号。

同一 Program 在两个调度点之间的多次提交**合并为一次查询**，结果版本取最新提交；每次提交的增量仍按顺序全部进入窗口。提交路径上不会同步跑查询。

积压有界：每个 Program 的待应用队列最多 `limits.backlog` 条，超出时丢弃最旧的一条并计入 `SqlStatus::dropped`。被丢弃的提交不进入窗口，但不会让 `revision` 出现空号。

每个 Program 的预算（`Limits::MAX`，宿主只能收紧，不能放宽）：

| 预算 | 上限 |
|---|---|
| 窗口 `window` | 1 到 64 次提交 |
| 查询文本 | 8192 字节 |
| 结果文本 | 16 KiB |
| 单次提交增量 | 256 项、256 KiB |
| 查询步数 | 20 次进度回调（每 1000 条虚拟机指令一次），超出即中断 |
| 待应用积压 | 64 条 |
| 消费者数 | 8 |
| 存活注册数 | 16 |
| 连续查询失败停用阈值 | 3 |

查询面沿用 `limited_select`：只读、不能 `ATTACH`、只读 `checkpoints` 与 `items` 两张表、函数白名单、最多 512 行、结果不超过 1 MiB、32 列、表达式深度 40、64 个变量。

每个 Program 的窗口是自己的内存 SQLite（`checkpoints(id, trigger_id, turn_no, ring)` 与 `items(cp, pos, body)`），别的 Program、归档文件和磁盘都看不到它。`id` / `cp` 是本地提交版本，不是归档节点 ID。

## 6. 失败恢复

只有查询本身的错误计入连续失败。查询出错时：

- 保留上一次成功的结果及其版本，消费者按 `min_version` 照常读取。
- 记录错误（`SqlStatus::last_error`）并把连续失败计数加一。
- 不忙重试：没有新的提交进入窗口，就不会再跑查询。
- 下一次提交进入窗口时重试；成功则清零计数与错误。

连续查询失败达到 `limits.failures`（默认 3）后 Program 停用：

- `SqlStatus::state` 为 `Disabled`，`disabled_reason` 写明连续失败次数和最后一次错误。
- `read` 返回 `SqlRead::Disabled { reason }`，`sample` 返回 `None`，不再发信号。
- 不再记录来源提交，不再查询，窗口被清空。`rebind` 返回 `Reject::Disabled`；要恢复只能 `revoke` 后重新注册。

入库失败（增量超过项数或字节上限）不计入连续失败：那条提交被丢弃而不是重试，计入 `SqlStatus::rejected`，原因记在 `SqlStatus::last_rejection`。同一次调度里既有入库失败又有成功查询时，不算失败。

## 7. 信号语义

```rust
pub fn signal(
    &mut self,
    k: &mut Kernel,
    caller: &Turn,                                   // 存活的 Program 轮
    now: u64,
    allow: impl Fn(Handle, Handle) -> bool,          // 宿主路由
    admit: impl FnMut() -> bool,                      // 准入
) -> Vec<Turn>;
```

- 只处理 `Owner::Trigger(caller.source())` 或 `Owner::Host` 的注册。
- 调用者必须是目标为 Program 或 Function 的轮，持有内核 `RUN | FIRE`，且未过期（与 `SqlProgram::signal` 相同）。
- Program 必须是 `Active`，来源代际没有变化，拥有者对来源当前代际仍有读权。
- 对每个声明了信号、结果版本达到 `min_version`、且结果与上次成功发给它的文本不同的消费者，调用 `Kernel::signal`。
- 内核信号语义原样生效：调用者 `SIGNAL` 位、可执行性、深度、消费者必须是信号来源、路由回调、准入。任一项不满足就不产生轮。
- 投递成功后，该消费者的“已发布结果”更新为当前结果。成功发射不等同于工具执行成功，宿主仍要 `finish` 或 `fail` 返回的每一轮。
- 投递被拒绝（准入拒绝、路由拒绝、权利被收回）时变化保持待发；之后的变化与它合并，下一次成功只发一次。
- 结果不变时不发信号。注册时的空窗口基线和换代后的新基线都算已发布。

文本注入没有信号：消费者在组装请求时通过 `read` / `sample` 取结果。

## 8. 读己之写

查询窗口只包含归档已确认可见的提交。沿用 `Archive` 的可见性确认：

- `Writer::key()` 返回写入者所属归档的标识；`Writer::visible()` 返回已提交的最大节点 ID。
- 提交进入窗口的条件：它在 `Writer` 所属归档里的节点 ID（由写入线程在 COMMIT 后盖在 `CachePoint` 上）存在且不大于 `visible()`。
- `run_due` 用非阻塞的 `visible()`，不会在调度线程上等待磁盘。需要严格屏障的宿主在调用 `run_due` 前先 `writer.wait_visible()?`。
- 没有交给 `Writer` 的提交永远不会被确认：它留在待应用队列里，最终被积压上限丢弃。
- 已发布的查询结果对后续发射的轮次立即可读；仍在推理或执行中的结果读不到，需要显式依赖或信号。

## 9. 状态与观测

`status(id) -> Option<SqlStatus>`：`state`、`min_version`、当前 `generation` 与 `revision`、最后一次成功结果的 `version`、连续查询失败次数、`last_error`、`disabled_reason`、`suspended_reason`、`last_rejection`、待应用条数 `pending`、被丢弃 `dropped`、入库被拒 `rejected`、查询次数 `runs`、最近一次查询时间 `last_run_us`、消费者数。`len`、`is_empty`、`ids` 给出存活注册。

`state` 取 `Active`、`Suspended`（来源读权暂时没有，见第 3 节）、`Disabled`（连续查询失败或钉住的来源代际消失，见第 6 节）。

## 10. 限制与边界

- 查询不带绑定参数。查询应显式排序，并避免在结果里携带无关的变化字段。
- 合并的是查询执行，不是增量：积压被丢弃时窗口内容有缺口，`revision` 仍然连续。需要每次变化的工作流应另用有序事件队列。
- `exact` 来源的 Program 在来源代际消失后停用；`following` 来源的 Program 在槽位空缺期间保持原状，等待下一代际。
- 注册表由宿主单线程独占持有，每个 Program 的内存库不跨线程共享。
- 预算限制的是虚拟机步数，不保证固定墙钟耗时。复杂检索、图像与大对象不进入这条路径。
- 注册不检查 Trigger 是否存活。指向另一个内核的引用在注册时被拒绝（`Invalid`）；指向本内核已消失 Trigger 的注册会被接受：空窗口基线立即可读（受 `min_version` 约束），`exact` 在下一次 `run_due` 停用，`following` 在槽位空缺期间保持空闲并等待下一代际，直到 `revoke`。
- 暂停期间到达的提交不会被补录；读权恢复后只处理队列里已有的提交和之后到达的提交。
- 窗口只在内存里，重启不恢复。

## 11. 与现有 `SqlProgram` 的关系

`history::SqlProgram` 与 `Resident::bind_sql` 没有改动：宿主在构造时固定来源、读者和 Feed，同步 `publish`，`sample` 与 `signal` 的签名和语义不变。`SqlRegistry` 是另一条路径：来源与消费者都是可变引用，权限由宿主 ACL 决定，更新在调度点执行，窗口只收归档已确认可见的提交。两者共用受限只读查询（`limited_select`）、窗口表结构和信号前置检查。

`Writer` 新增 `key()`，只读，不改变入队、可见版本和排空语义。

## 12. 复现

在仓库根目录执行：

    cargo check --offline --locked --all-features --manifest-path kernel/Cargo.toml
    cargo test --offline --locked --all-features --manifest-path kernel/Cargo.toml --test sql_program --test history --test context_acl
    cargo test --offline --locked --all-features --manifest-path kernel/Cargo.toml --test sql_source

测试覆盖：注册权限与上限（每种拒绝都断言没有记录、编号未被消耗）；另一个内核的引用被拒绝；`min_version` 不足时不返回旧值；来源换代与 `rebind` 后版本重新计数；换代到下次调度点之间旧结果已过期；钉住的来源不跟随；新代际不可读时暂停、恢复读权后继续；来源读权被收回后停止摄入与读取、恢复后继续；Program 之间的隔离；窗口上限；归档确认前后的读己之写；积压合并与上限；步数与输出预算超限不泄漏部分结果；入库被拒不计入连续查询失败；一次失败保留旧结果并在下次提交后恢复；连续失败停用及原因；只有获权消费者收到变化信号且结果不变时不发；撤销。

## 13 文本生产与变化检测（`kernel/src/sql_source.rs`）

本节说明 `kernel/src/sql_source.rs`。它为契约里的 `sql` 输入块生产注入提示的文本，并提供带去重的变化检测。它与第 2–9 节的 `SqlRegistry` 是两条路径：注册表把来源 Trigger 的提交增量放进自己的内存窗口，在调度点查询，经内核信号唤醒消费者；本模块直接对归档做受限只读查询（`Archive::select_as`），身份是读取的那一轮。它不向信号总线发布，不接触内核，也不修改 `history.rs`、`prompt.rs`、`harness.rs`；只用这三个模块和 `contract` 的公开接口。

### 13.1 命名程序

`SqlSource` 持有按名字注册的 `Program`：

| 构造 | 含义 |
|---|---|
| `Program::new(query)` | 受限只读查询，1 到 8192 字节 |
| `.with_bindings(&[&str])` | 文本绑定，按 `?1`、`?2` 的顺序，至多 64 个 |
| `.over_nodes(&[i64])` | 把程序钉在指定的归档节点上，1 到 4096 个；不钉时是 `NodeScope::Visible`，即“调用者可读的全部” |
| `SqlSource::register(name, program)` | 名字必须是 `sql:<name>` 能带的标识符：非空、只含 ASCII 字母数字和下划线、至多 124 字节；重名返回 `Reject::Duplicate`，不覆盖 |

另有 `unregister`、`program`、`names`。注册不接触归档，查询是否合法在产出时才知道，错误表现为 `Failed`。

### 13.2 四种状态

`SqlSource::text_for(turn, block, archive) -> SqlText`：`turn` 是正在组装的轮，`block` 是 `SqlBlock { position, feed }`（块在 `input.blocks` 里的位置，以及配方要求宿主解析的那个 Feed），`archive` 是查询连接。`SqlText::text()` 给出注入提示的文本，`state()` 与 `truncated()` 给出状态和截断标记。四种状态的文本前缀各不相同：

| 状态 | 条件 | 文本 |
|---|---|---|
| `Rows { text, truncated }` | 查询成功，至少一行 | `[sql] rows: N`，之后每行一个 JSON 数组 |
| `Empty` | 查询成功，没有行 | `[sql] empty` |
| `NotWired(reason)` | 块没有接到已注册的程序 | `[sql] not-wired: 原因` |
| `Failed(message)` | 没有结果 | `[sql] failed: 消息` |

`NotWired` 的原因：

- 轮次没有配置快照（旧式槽位）。
- Feed 不是文本 Feed、属于采集 Feed、不是该块绑定的那个 Feed；`input.blocks` 没有这个位置。
- 该位置的块不是 `sql` 块、被禁用、读的是信号负载（`source: "signal"`，由内核自己解析），或它的 `source` 不是 `sql:<标识符>`。
- 名字没有注册。

`Failed` 的消息：`not authorized`、`not yet visible`、`query failed: …`（查询本身出错）、`query budget exceeded`、`invalid query`、`archive unavailable`。

### 13.3 限额与截断

`TextLimits { max_rows, max_bytes }` 默认 64 行、4096 字节。上限是 `TextLimits::MAX`（512 行、16 KiB，即 `select_as` 自己能返回的最大结果），字节下限是 256；宿主只能收紧。

- 行数超过 `max_rows`：多出的行不渲染。
- 整段文本（含计数头和截断标记）不超过 `max_bytes`；会越界的那一行按字符边界截断。
- 正文恰好填满预算时，后面的行既不写也不计数，不会留下空行。
- 截断时计数头写成 `[sql] rows: 已显示 of 总数 (truncated)`，`truncated()` 为真。
- `select_as` 自身的结果上限先于这些限额生效，那时是 `Failed("query budget exceeded")`，不带部分结果。

### 13.4 身份与权限

身份由宿主提供：`SqlSource::new(|turn| -> Option<Principal>)`，宿主决定每个 Trigger 的 id、Ring 和 clearance。返回 `None` 即 `Failed("not authorized")`。

查询一律走 `Archive::select_as(who, …)`：调用者只能看到它被授权读取的节点，字段级授权由归档裁剪。模块在此之上做三件事：

- 归档非空而调用者一个节点都读不到：`Failed("not authorized")`，不是 `Empty`。归档为空时没有节点可谈，按查询结果返回 `Rows` 或 `Empty`。
- `NodeScope::Nodes` 的程序：列出的节点只要有一个不在调用者可读集合里，就是 `Failed("not authorized")`，查询不执行；节点不存在与无权读取读起来一样。
- 受限查询面之外的东西一律 `Failed("not authorized")`：归档自己的表（`archive`、`payloads`、`segments`），以及被禁用的语句和函数（如 `sqlite_master`、`random()`、`DELETE`、`ATTACH`）。其它错误是 `Failed("query failed: …")`。

未授权的文本里没有任何归档内容。

### 13.5 读己之写

`text_for` 读的是查询连接此刻能看到的内容：写入线程还没提交的提交不在其中。要让一轮读到刚提交的提交，宿主把入队交给本模块：`SqlSource::enqueue(&writer, point)`，它就是 `Writer::enqueue` 加记账。绕过它直接 `writer.enqueue` 的提交，本模块的追平判断看不到。

进度按写入队列分别确认。即使两个 `Writer` 打开同一份归档，等待其中一个也不能确认另一个的写入。`Writer::key()` 仍标识归档，用于检查节点归属。恢复写入器后，重新入队的点由新队列确认。

| 入口 | 阻塞 | 辅助线程 | 语义 |
|---|---|---|---|
| `caught_up(&writer) -> bool` | 否 | 不启动 | 经 `enqueue` 交给该写入线程的提交是否全部已提交 |
| `text_for_now(turn, block, archive, &writer)` | 否 | 不启动 | 已追平则产出文本，否则 `Failed("not yet visible")` |
| `barrier(&writer) -> bool` | 是，无期限 | 不启动 | 等到追平并记下来；写入线程先停下则 `false`。给宿主自己的等待队列 |
| `text_for_fresh(turn, block, archive, &Arc<Writer>, budget)` | 是，至多 `min(budget, max_wait)` | 至多一个 | 等到追平后产出；预算用完或写入线程先停下则 `Failed("not yet visible")`，不返回旧值 |

- `max_wait` 默认 `DEFAULT_MAX_WAIT`（50 ms），`with_options` 可配，硬上限 `MAX_WAIT`（3600 秒）。实际等待是 `min(budget, max_wait, 3600 秒)`。
- 预算为零不等待、不启动辅助线程，结果恒为 `Failed("not yet visible")`。
- 接线检查和授权检查先于等待：未接线或未授权的轮次不会等写入线程。
- 辅助线程：同一来源同一时刻至多一个，在 `Writer::wait_visible()` 上等待。每个调用有自己的应答通道，只确认该写入队列在等待前已采样的进度。预算用完的调用留下的辅助线程在写入线程追上或停下后自行退出。它持有 `Arc<Writer>` 的一个克隆，从不被 join，`SqlSource` 析构立即返回；宿主若要 `Arc::try_unwrap(writer)`，先 `writer.wait_visible()` 再取。
- `Writer` 在归档被别的连接锁住时会直接失败并停止，此后 `barrier` 与 `text_for_fresh` 都报未追平。
- 调度线程只用 `text_for_now`。`text_for_fresh` 只给调度线程之外的调用者。

### 13.6 变化检测

`Subscription { subscriber, position, config, principal }` 是一个订阅：哪个 Trigger 的哪个块，按哪个身份读。键是 `(subscriber, position)`。

`ChangeDetector::poll(subscriptions, archive, now) -> Vec<Change>` 对每个订阅求值，返回对它来说新的结果。指纹是状态和文本的摘要。

- 订阅第一次被观察到的结果是基线：记住，不报。基线永不淘汰。
- 此后只有订阅没记住的指纹才报一次。记住的指纹不再报，无论它是变化后出现的，还是恢复成的旧值。
- 因此：一次变化报一次；变化后又恢复原值再变化，不重复报；两次轮询之间的多次提交合并为至多一次报告（最新结果）；`Empty` 与 `Rows` 互转算变化，文本相同不算；`NotWired` 与 `Failed` 也是结果，接线或授权变化同样只报一次。
- 已报指纹按报告顺序保留最近 `memory` 个（默认 `DEFAULT_MEMORY` = 256，`with_memory` 可改）。滑出窗口的已报指纹不再被记住，再次出现时按新值报一次。`with_memory(source, usize::MAX)` 不淘汰已报指纹。
- 默认有界的理由：一个指纹 24 字节；不淘汰已报指纹时，一个结果每轮都变的订阅每轮多一个指纹，按 5 秒一轮约 17,280 个/天、约 0.4 MB/天/订阅，10 个订阅一年约 1.5 GB，且没有回收路径，对常驻宿主不可接受。有界时上界是 `DEFAULT_MAX_TRACKS`（256 个订阅，`with_track_limit` 可改）×（256 + 1）× 24 字节，约 1.6 MB，容器容量最坏再翻倍。
- 订阅数到上限时，新订阅到来会淘汰最久未轮询的那个；被淘汰的订阅下一次轮询重新取基线。
- 同一批里重复出现的订阅只轮询一次。
- `forget(subscriber, position)` 清除记忆，下一次轮询把结果当基线。

`Change { subscriber, position, at_us, fingerprint, text }`。检测器只读：不发布信号，不接触内核。`poll` 没有读己之写，它读归档已提交的内容。

### 13.7 接线指南

提示组装，在宿主 `responses_request` 的 resolve 闭包里：

```rust
let writer = Arc::new(Writer::start(archive_for_writer, 256)); // 写入连接
let reader = Archive::open(&path)?;                            // 查询连接，同一个文件
let sql = SqlSource::new(|turn| identities.principal_of(turn.source()));
sql.register("latest", Program::new(LATEST)?)?;

// 提交路径：入队交给本模块
sql.enqueue(&writer, cp.clone())?;

// 宿主自己的等待队列，不在调度线程上
sql.barrier(&writer);

// resolve(feed)，调度线程：
let block = SqlBlock::of(feed);
let text = sql.text_for_now(&turn, block, &reader, &writer);
return Some(Sample::Text(text.text()));
```

- 调度线程只用 `text_for_now`：它不阻塞、不启动线程。未追平时它返回 `[sql] failed: not yet visible`，宿主把这一轮（或这个块）放进自己的等待队列，等 `barrier` 之后再组装。
- 不在调度线程上的调用者需要带期限的等待时用 `text_for_fresh`，默认最多等 50 ms。
- 入队必须经 `SqlSource::enqueue`；否则追平判断看不到那些提交，`text_for_now` 会把旧值当成新值。
- 宿主按 `turn.config()` 与块位置判断这是不是 `sql` 块；其它块不走本模块。`source: "signal"` 的块由内核自己取负载，不会到 resolve；到达本模块时是 `NotWired`。
- 宿主需要提供：每个 Trigger 对应的 `history::Principal`、对应的归档读授权（`Archive::grant`）、一块独立的查询连接、`Arc<Writer>`。
- 文本直接注入：四种状态的前缀是给模型看的，不要再加工。

变化唤醒：

```rust
let subs: Vec<Subscription> = /* 每个 (Trigger, 块位置, 配置快照, 身份) */;
for change in detector.poll(&subs, &reader, now) {
    // 由集成线决定如何唤醒 change.subscriber；本模块不发布信号
}
```

- 订阅列表由宿主维护：Trigger 创建、热替换、删除时增删；换代后用 `forget` 或换键。检测器自己也会淘汰最久未轮询的订阅。
- 被唤醒的轮次重新组装提示时读到的是最新文本。

### 13.8 限制

- 每次产出都把调用者可读的全部节点投影进内存库再查询（`select_as` 的做法），代价随可读范围增长；`poll` 对每个订阅各做一次。
- 限额是文本的限额，不是查询的限额。
- 块的 `params` 不参与查询。
- `SqlSource` 析构不等待任何线程；仍在等待的辅助线程至多一个，持有 `Arc<Writer>` 的一个克隆。
- 已报指纹的记忆有界，滑出窗口后可能重报一次（见 13.6）。

## 14. Host 接线：阶段 1（Host-owned 只读窗口核心）

本节记录 2026-12-29 的 Host 阶段 1 接线。它只覆盖 Host 自己持有的动态 SQL Program 的**注册、提交窗口、调度、状态与文本读取**；`sql` 块自动注入（阶段 2）和结果变化信号（阶段 3）**尚未实现**，不能把本节当作完整动态 SQL Program 已接入模型/配置。第 2–9 节的库语义仍是唯一来源，§13 的静态路径不变。

### 14.1 入口与 opt-in

- 显式 opt-in：Host 默认没有注册表（`sql_registry: None`）。只有受信 Rust 嵌入代码调用 `Host::sql_register` 并通过 Host 预检（归档已接、无 signal consumer、无 `SIGNAL_FEED_ID_OFFSET` feed）后才惰性创建注册表；该预检在库的 query 校验之前，因此首次调用即使 query 非法也可能留下一个空的 `Some`（无记录、不耗 id）。未 opt-in 时每个未停止的 `drive` 尾部仍调用 `poll_sql_registry` 做一次 `Option` 检查（有 registry 时才继续取 writer；不是“零开销”），但不 observe、不执行 `run_due` 查询；创建后即使没有 Program 也做同样的检查。没有 HostConfig 字段、JSON 配置、CLI、`tg` 或模型工具入口；未新增 bus 事件。
- 方法（均 `#[cfg(feature = "sqlite")]`）：
  - `Host::sql_register(source: TriggerRef, query: &str, window: u32, min_version: u64, consumers: &[Consumer]) -> Result<SqlId, Reject>`
  - `Host::sql_revoke(id: SqlId) -> bool`
  - `Host::sql_rebind(id: SqlId, source: TriggerRef) -> Result<(), Reject>`
  - `Host::sql_status(id: SqlId) -> Option<SqlStatus>`
  - `Host::sql_read(id: SqlId, consumer: Handle, feed: Feed) -> SqlRead`
- 没有 `owner` 参数：`sql_register` 恒以 `Owner::Host` 注册；注册表用 `SqlRegistry::new(&kernel)` 的默认全拒 ACL 创建，本 Host API 无法表达 `Owner::Trigger`，更不会放宽它。`status.owner` 必为 `Owner::Host`。不提供改 query/limits/owner 的后续接口。
- 阶段 1 **只接受普通文本消费者**：任一 `Consumer.signal == true`（含 `Consumer::both`），或 `consumer.feed` 带 `SIGNAL_FEED_ID_OFFSET`（signal-source `sql` 块的真实 Text Feed），在创建注册表、分配编号前返回 `Reject::Invalid`，不产生记录也不消耗 `SqlId`。不把注册“成功”后永不投递信号，也不把 signal-source Feed 当普通文本消费者接受。
- 未接归档（`!archive.is_wired()`）也以 `Reject::Invalid` 拒绝；没有归档 writer 时提交永远不会进入可见窗口。
- 失败的库检查（`Reject::Query/_`、`Reject::Limit`、`Reject::SourceUnreadable` 等）均不产生记录、不消耗 `SqlId`；编号从不复用。`sql_revoke` 对不存在/未 opt-in 返回 `false`；`sql_rebind` 对未知/未 opt-in 返回 `Reject::Unknown`；`sql_status` 返回 `None`；`sql_read` 返回 `Unknown`。
- query 是**受信嵌入代码写死的受限只读 SELECT**，不是模型/用户提供的自由 SQL。沿用 `history::SqlRegistry` 的 `limited_select` 范围与预算（见 §5、§7–§9）：**不接收绑定参数**（`SqlRegistry` 目前只收固定 query 文本，Host 也不从外部请求取参数）；只允许白名单表/函数，只读，受步数/行/字节/单提交/积压/失败等上限约束（步数是 VM 步数预算，不保证固定墙钟超时，见 §10）。写、ATTACH、`sqlite_master`、`randomblob` 等在注册即 `Reject::Query(_)`。Host 不新增 SQL 解析面，查询只看该 Program 自己的私有窗口，不比静态路径更宽。Host 是授权根 `Owner::Host`；本 API 不向模型/Trigger 暴露，也不改变归档 Principal/clearance、ROI 或模型组装权限（注册表窗口不是归档投影，不宣称可服务非 Host owner）。

### 14.2 提交与调度

- `host/llm.rs::commit` 只在 `host.archive().commit(Some(round.source), point.clone())` 已返回 `Ok` 后调 `observe_sql_commit(point)`；observe 仅入队、不查询、不等盘；abort/冲突/commit 返回错误的模型轮不 observe，`archive.save` 的根/编辑节点也不 observe。
- 调度点：`drive` 尾部仅在 `!stopped_now && !settle_only && self.estopped.is_none()` 时调用 `poll_sql_registry`（静态 `poll_sql_changes` 保留原有 `if !stopped_now` 守卫，本提交不改其语义），通过 crate-private `ArchiveHost::writer()` 取已有 `Writer`，非阻塞调用 `SqlRegistry::run_due(kernel, writer, now)`，只应用 writer 已确认可见的提交；每个 dirty Program 一次查询。commit 线程不查询，不在调度点等待 writer。
- writer 提交后的已有 notifier 仍由 Host 安装；恢复 writer 也保持它，因此无需新增定时轮询/唤醒通道。`next_wake_us` 没有新增注册表条目；没有提交、没有 stop 时注册表不产生额外 wake。
- 阶段 1 不调用 `SqlRegistry::signal`、不产生 Turn、不改 admission；因此没有信号 caller/命名信号语义。**Stop/estop 后不运行 registry 的 `run_due`**：已 estopped 的 settle pass 到达尾部时 `stopped_now` 仍可能是 false（该变量只记本 pass 新消费的 Stop），所以 registry 门额外显式检查 `!settle_only && estopped.is_none()`，`poll_sql_registry` 自身也复核 `estopped.is_none()`。已 observe 且 writer 已确认可见、但尚未被调度点应用的 pending 在 Stop/estop 后保持 pending：`runs`、`revision`、`last_run_us`、结果和 `sql_read` 均不推进，也不执行查询。
- 注册表在内存中，重启不恢复；不持久化到归档/checkpoint。

### 14.3 文本读取与边界

- `Host::sql_read` 先拒收任何 `feed.id & SIGNAL_FEED_ID_OFFSET != 0` 的 Feed（一律 `SqlRead::Denied`，即使外部绕过注册预检），其余再走 `SqlRegistry::read(kernel, id, consumer, feed)`：必须仍是登记的 consumer Handle、登记的 Text Feed，且 `kernel.feeds(consumer)` 中存在同 id/kind 的 Feed；否则 `SqlRead::Denied`。`Ready` 给文本与版本；`VersionInsufficient` 不返回旧值；Pending/Disabled/Suspended 等按库状态返回；未知/未 opt-in 为 `Unknown`。
- 阶段 1 **不会**把结果渲染进模型提示、不会替换/覆盖 `sql` 块、不会回退到静态 `SqlSource`，也不改变 `round_reads_sql` / archive deferral 规则。`sql_read` 只供受信嵌入代码调用；静态 `sql:` 块仍走 §13。阶段 2 如果要做块绑定，必须先定绑定语法/优先级/未 Ready 文本/是否纳入 deferral（设计文档 D3/D4），当前不存在。
- `source == "signal"` 的 `sql` 块持有带 `SIGNAL_FEED_ID_OFFSET` 的 `Kind::Text` Feed；内核先消费 signal payload。阶段 1 在 `sql_register` 预检拒收这类 consumer（`Reject::Invalid`），`sql_read` 对这类 Feed 直接返回 `SqlRead::Denied`，不让显式读取把它漏成普通文本；它不经过本 API 的文本通道。
- 信号（D5）留待阶段 3：当前 Host API 拒收所有 `signal:true` 以及带 `SIGNAL_FEED_ID_OFFSET` 的 consumer/Feed；没有 host-root caller 或命名 signal 契约，不伪造 Turn。

### 14.4 当前未完成的用户可见面

- 没有 `sql_programs` 动态注册语法；没有 `sql_programs` 运行期增删/重绑；没有模型 `sql` 工具注册。
- 没有动态 SQL 结果进 prompt 的 `sql` 块；没有变化触发的 registry 信号；没有 `sql.registered` 等事件。
- 因此 P1-3 仅闭合到“Host-owned 只读窗口核心”阶段；完整动态 SQL Program（阶段 2/3）与任何非 Host owner 授权仍未实现，勿把本 API 说成模型可直接使用的动态 SQL。

### 14.5 测试

- `kernel/tests/sql_registry_host.rs`（需要 `sqlite`）：真实 `Host` + scripted model；覆盖 opt-in 前 no-op、Host owner、signal/both 与 signal-offset Feed 预检拒收且不耗 id、受限查询拒收、consumer/feed 复核（含 offset feed 读取 Denied）、失败轮不 observe、成功提交调度后读取、`min_version` 不返回旧值、`rebind` 清空旧源窗口、`revoke` 后 Unknown；以及：持外部 SQLite 写锁时已 observe 的提交保持 `pending`/旧 `revision`/旧 `runs`/旧文本，writer 可见但未到调度点时仍不推进，`estop` 与 `StopHandle.stop()` 后的多步 settle 不推进 `runs/revision/last_run_us/result`；writer 注入失败后 pending 不丢失、恢复后只应用一次；两个 pending 提交等到都可见后由一次 `run_due` 合并（`pending 0, revision 2, runs 1, [[2]]`）；`window=2` 三次提交的查询为 `count(*), min(id), max(id)` 加 `(SELECT count(DISTINCT cp) FROM items)`，结果依次 `[[1,1,1,1]] -> [[2,1,2,2]] -> [[2,2,3,2]]`，滚动淘汰最旧 checkpoint 并核对 items 只保留仍存 checkpoint 对应的 delta 行（未断言 delta 具体内容或 trigger_id 来源标注）；`TriggerRef::exact(source)` 被 `sql_register` 接受并正常读到 `[[1]]`，经 `Host::kernel_mut().revoke(None, source, Rights::ALL, ...)` 让 pinned generation 消失后，下一次调度点把 Program 置为 `SqlState::Disabled`（reason 含 gone、`sql_read` 返回 `SqlRead::Disabled`、`sql_rebind` 返回 `Reject::Disabled`）；`TriggerRef::following(source)` 在源代际两次提交读到 `[[2]]` 后经 `Host::kernel_mut().revoke` 退休，空槽期间（含调度点）Program 保持 `Active` 且 `sql_read` 返回 `VersionInsufficient { have: 0, need: 1 }`；同槽注册新代际后、换代调度点前仍返回过期的 `VersionInsufficient`，调度点清空旧窗口并重启版本（`generation` 增 1、`revision` 0、基线 `[[0]]`），新代际一次提交后只读到 `[[1]]`；`archive.commit` 队列满 backpressure 时新轮停在 Committing、registry 保持 `pending 0/runs 0/revision 0` 与 `[[0]]`，释放写锁后恰好提交一次并只 observe/调度一次（`revision 1, [[1]]`，不重发模型请求）；stale edit/head CAS 冲突时新轮在满队列等待中 abort 且 registry 保持 `[[0]]`，释放锁后仍不 observe、不改 winning head；失败 writer 上新轮提交在提交预检被显式拒绝：该轮已发出模型请求但 `RoundAborted` 原因含 `archive commit failed`，不增加 pending 点、不移动 head、registry 保持 `[[0]]`，`recover_writer` 后仅首个已接受点应用一次（pending 0、revision 1、runs≥1、`[[1]]`）。
- 可达性与限定：`Host::sql_register(source: TriggerRef)` 不检查 `follows()`，把公开的 `TriggerRef::exact`/`following` 原样交库；`Owner::Host` 恒可读，所以 `Suspended`/读权撤回在本 Host 表面当前不可触发（需非 Host owner ACL）。`TriggerRef::exact` 的 pinned generation 可由 `Host::kernel_mut().revoke` 结束，已由上面的 Host 测试覆盖 exact→Disabled；`following` 跨代际/空槽已由上述 Host 测试覆盖。`archive.commit` 握手的 backpressure 延迟提交、stale edit/head CAS 冲突拒绝新轮与失败 writer 上新轮提交被拒的完整路径均已由上述 Host 测试覆盖。既有库测 `sql_program/sql_source` 与 Host 静态 SQL 测（`w3_stream/w6_context`）仍需在合并前独立运行确认回归。
