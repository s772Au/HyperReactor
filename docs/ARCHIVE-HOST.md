# 上下文归档宿主模块（T-RESTORE-B）

`kernel/src/archive_host.rs` 是把 `history::Archive`（不可变检查点归档）、`history::Writer`（异步落盘）、`sql_source::SqlSource`（SQL 输入块文本）接到模型轮上的独立模块。它不持有 `Host` / `ModelRound` 的内部状态，只依赖 `history` / `sql_source` / `prompt` / `host::intent::EditOp` / `Harness` 的公开接口；`host/**` 的接入由宿主负责人完成，步骤见第 9 节（本次修订了同轮 `Edit` 的在途前缀、`Harness` 共享归档、`sql:` 块配置来源与接线顺序）。

模块受 `#[cfg(feature = "sqlite")]` 保护。宿主集成测试见 `kernel/tests/archive_host.rs`。写入进度还涉及 `history::Writer` 的队列票号和 `sql_source::SqlSource` 对每个队列的确认记录。

## 1. 构造与所有权

| 入口 | 含义 |
|---|---|
| `ArchiveHost::open(path) -> Result<Self, Error>` | 打开磁盘归档（不存在则建表）并启动异步 `Writer`。读/编辑连接与写入连接各一条，共享同一个 WAL 文件。`path` 原样记作 `location`。 |
| `ArchiveHost::in_memory() -> Result<Self, Error>` | 每 Host 唯一的私有临时 SQLite 文件（`%TEMP%/hyperreact-archive-host-<pid>-<n>-<nonce>.sqlite`，真实 WAL、`synchronous=OFF`），同样有读/编辑连接和异步写入线程；每个连接（host 读、writer、Harness）持有同一清理 guard，最后一个连接与 host 都 Drop 后删除 db 与 `-wal`/`-shm`/`-journal` 侧车文件。`location()` 返回该临时路径。不要改用 shared-cache `:memory:`：其无法使用 WAL，宿主读与 writer 写并发会返回 `SQLITE_LOCKED: database table is locked: checkpoints`，`busy_timeout` 无法解决。 |
| `ArchiveHost::unwired() -> Self` | 未接归档：`edit`/`save`/`commit`/`sql_query`/`prefix`/`branch_of`/`set_head`/`open_connection`/`attach_harness` 返回 `NoArchive`；`query` 返回 `SqlText::NotWired("no archive is wired into this host")`；`await_writes`/`caught_up` 为 `false`。 |
| `is_wired() -> bool`、`key() -> Option<[u8;16]>`、`location() -> Option<&str>` | 是否已接、归档标识、磁盘路径或 host 私有临时文件路径。 |
| `open_connection() -> Result<Archive, Error>` | 对同一 `location` 再开一条连接（磁盘/私有临时文件都是同一文件的另一个 WAL 连接；临时文件连接同样持有清理 guard）。 |
| `attach_harness(&self, harness: &mut Harness) -> Result<(), Error>` | 把同一归档挂进 `Harness`：内部 `open_connection()` 后调 `harness.set_archive(Some(archive))`。见第 6 节。 |
| `close(self) -> Result<(), Error>` | 关闭写入线程（有界等待单槽等待者松手）并返回写入线程结果。 |

`ArchiveHost` 内部持有：

- `archive: Option<Archive>`：读、查询、`edit_as`、`save` 用的连接；
- `writer: Option<Arc<Writer>>`：`commit` 排队的异步落盘线程；
- `sql: SqlSource`：`Program` 注册表、身份闭包、文本限额；
- `identities`：Trigger 句柄 → `Principal` 的推导/覆盖表与 clearances；
- `heads`：`Option<Handle>`（`None` 是宿主根）→ 当前检查点映射（`Node(id)` 或尚未落盘的 `Pending(point)`）；
- `events`：成功编辑的事件日志；
- `location`：磁盘路径或内存 URI，供 `open_connection` / `attach_harness` 使用；
- `wait_slot`：单槽等待者状态（第 7 节）。

## 2. 身份、权限与映射

- **Principal 推导**：`RoundRef.trigger` 为 `None` 时是可信宿主根 `Principal::host()`，不受授权与清除级别限制。为 `Some(handle)` 时由句柄推导：id = `harness::id(handle)`（`T1`、`T2.3` 这类写法），Ring 取 `RoundRef.ring`，clearance 取该句柄的配置，缺省 0。`set_principal(handle, principal)` 可显式覆盖，`set_clearance(handle, n)` 设置清除级别（与 `Harness::set_clearance` 同义）；`principal(&round)` 可查看推导结果。
- **授权**：所有非宿主操作最终落到 `Archive::edit_as` / `Archive::select_as` / `Archive::authorized`，即 T-C1 的 ACL。`edit_as` 在读取内容前完成授权：`edit`（源节点）+ 不限字段 `read`（来源链全部节点）；`into = Some(target)` 另需 `write`（目标分支）。被拒返回 `Error::NotAuthorized`，归档、节点数、授权、事件均不变。
- **当前检查点映射（`heads`）**：表示“本 host 最近一次为这个 Trigger 保存/提交/编辑的节点”：
  - `commit(trigger, point)` 把 `point` 记为 `Pending(point)`；`await_writes` 追平后 `head(trigger)` 从 `point.storage` 读出本归档给它的节点 id。未提交前 `head` 为 `None`，不返回旧节点。
  - `save(trigger, &point)` 同步落一个点（初始前缀、宿主根）并把 `trigger` 映射到新节点。
  - `set_head(trigger, node)` 显式绑定到一个已存在节点（不存在返回 `UnknownNode`）。
  - 成功的 `edit` 把该 Trigger（或宿主根）的映射推进到新编辑节点；同一轮后续编辑、下一轮 `RoundRef::mapped(handle, ring)` 都基于该映射。
  - **注意**：`head` 是“归档最近提交/编辑节点”，不总是等于 `context.follow = false` 时下一轮实际使用的前缀。两种 follow 下 `head` 与下一轮前缀的对应见 §9.5 表。
- **分支**：`branch_of(node)` 返回节点所属分支根：编辑节点取 `edited_into`，普通节点取 `parent` 链根（即 `Archive::chain(node)[0]`）。编辑前测得的 `previous_branch` 与结果 `branch` 不同即跨分支编辑（`EditOutcome::rebranched()`）。

## 3. API

### 3.1 查询

```rust
pub fn query(&self, turn: &Turn, block: SqlBlock, budget: Duration) -> SqlText
```

- `budget == 0`：调用 `SqlSource::text_for_now`，**不阻塞**调用线程。若本 host 经 `commit` 入队、尚未被 `await_writes` 追平的写入仍未覆盖，返回 `SqlText::Failed("not yet visible")`（文本 `[sql] failed: not yet visible`），绝不返回旧值。
- `budget > 0`：先取同一份非阻塞结果；只有它恰为 `"not yet visible"` 时再走 `SqlSource::text_for_fresh(..., budget)`，等至多 `budget`（受 `sql_source::MAX_WAIT` 上限），超时仍是 `"not yet visible"`。这是宿主等待队列的路径，不要在内核调度线程上调用。
- 未接归档：`SqlText::NotWired("no archive is wired into this host")`。
- 未注册 `Program`、块位置不存在、Feed 不是文本、轮次没有配置快照：`SqlText::NotWired(reason)`（原样来自 `SqlSource`，例如 `no SQL Program named latest is registered`、`input.blocks has no block at position 9`）。
- 轮次身份未注册/未授权：`SqlText::Failed("not authorized")`。
- 查询本身失败：`SqlText::Failed("query failed: ...")`（单前缀）。
- 成功且有行：`SqlText::Rows { text, truncated }`；成功无行：`SqlText::Empty`。文本限额来自 `SqlSource`（`TextLimits`，默认 64 行 / 4096 字节，超出带 `(truncated)` 头）。

```rust
pub fn sql_query(&self, round: &RoundRef, query: &str, args: &[Value]) -> Result<SqlText, Error>
```

供模型发出的 `Sql { query, args }` 意图使用（`IntentKind::Sql` 不是配置里的 `sql:<name>` 块）。以 `RoundRef` 的身份调用 `Archive::select_as`，读出该调用者可读的节点并按字段授权收窄；渲染格式与 `SqlText::Rows` 一致，共用 `TextLimits`。

- `NoArchive`：未接归档。
- `NotAuthorized`：非宿主且归档非空、但调用者可读节点集为空；或受限 SQL 面拒绝（隐藏表 `archive`/`payloads`/`segments`、禁止语句）；或 `select_as` 返回 `Denied`。
- `QueryFailed(msg)`：SQL 执行错误，`msg` 为裸原因（如 `no such table: missing`），`Display` 才加一次 `query failed: ` 前缀。
- `Rejected(reason)`：空查询/超 8192 字节、绑定数超 64、绑定值不是字符串/数字/布尔、查询预算或语句非法。
- 成功：`Ok(SqlText::Rows { .. })` / `Ok(SqlText::Empty)`。

`sql_query` 是同步读，不走异步落盘队列；它读的是归档当前已提交状态，和 `query` 的 `text_for_now` 一样能看到已 `edit` 的新节点。

`query` 的 `SqlText` 可用 `Error::from_sql_text(&SqlText) -> Option<Error>` 归入统一错误分类（§4）。

### 3.2 编辑

```rust
pub fn edit(&mut self, round: &RoundRef, intent: &[EditOp]) -> Result<EditOutcome, Error>
```

`EditOp` 与 `host::intent::EditOp` 一一对应，并实现了 `From<&host::intent::EditOp>` / `From<host::intent::EditOp>`：

| `EditOp` | `history::Op` | 语义 |
|---|---|---|
| `Keep(n)` | `Keep(n)` | 保留游标起 `n` 个原单位；未提及的尾部保留。只含 `Keep` 且覆盖全部项时，把当前上下文固定为一个新检查点。 |
| `Delete(n)` | `Delete(n)` | 删除 `n` 个单位；不能删/替换 `system` / `developer` 项，否则 `Rejected`。 |
| `Edit(n, text)` | `Edit(n, text)` | 把 `n` 个单位替换为一条 `{"role":"user","content": text}` 消息；不能覆盖受保护项，不能拆散调用/结果配对（否则 `Rejected`）。 |

操作共享一个从 0 开始的游标，计数必须为正且不越过剩余项；`intent` 为空直接 `Rejected`。`edit` 只走 `Archive::edit_as`：在源节点上生成一个**新的不可变编辑节点**（`parent = NULL`、`edited_from = source`、`edited_into = 目标分支根`），绝不原地改旧节点或旧分支。目标节点取自 `round.node`；为 `None` 时取 `head(round.trigger)`（尚未可见或无映射时 `Rejected("no visible checkpoint is mapped to this round")`）。`round.into` 为 `Some(t)` 时是一次跨分支编辑，结果记入 `t` 所在分支，需要目标分支的 `write` 授权，否则 `NotAuthorized`。

`EditOutcome`：

| 字段 | 含义 |
|---|---|
| `node: i64` | 新编辑节点号 |
| `branch: i64` | 新节点所属分支根（新节点的 `edited_into`） |
| `previous_branch: i64` | 源节点编辑前所属分支根 |
| `source: i64` | 被编辑的源节点 |
| `actor: String` | 记录在节点与 `edit_index` 上的操作者 id（宿主根为 `"host"`） |
| `prefix: Arc<CachePoint>` | `Archive::load(node)`，下一轮应使用的完整、自包含前缀；其 `storage` 已盖本归档与 `node` 的标记 |
| `prefix_items: usize` | `prefix` 的项数（下一轮前缀长度） |
| `source_items: usize` | 源节点的项数 |
| `rebranched() -> bool` | `branch != previous_branch` |

编辑在 `archive` 连接上同步提交，所以编辑后的内容对紧接着的 `query` / `sql_query` 立即可见（无需 `await_writes`）。`prefix` 带着 `node` 的存储标记：以它为父保存的新分支点（`Archive::save` 或 `commit` → `Writer`）会停在已保存的编辑节点，只插入新节点并把它的 `parent` 设为 `node`，不会重复保存编辑前缀。**前提是提交的那个点确实以它为父**：同一在途轮次的 `Turn.recipe.point` 必须用 `rebase_turn` 重写，见 §3.4 与 §9.3。

`ArchiveHost` 不提供“删除节点”：`Archive` 是不可变归档；`Delete` 是生成一个删去相应项的新节点。`edit_field_as` 不在此模块暴露（模型 `Edit` 意图是整项算子）。

#### 在途轮次与前缀写回

```rust
pub fn rebase_turn(turn: &mut Turn, outcome: &EditOutcome) -> Result<(), Error>
pub fn turn_prefix(turn: &Turn) -> Option<Arc<CachePoint>>
```

- `rebase_turn` 改写**在途 `Turn` 自己的** `recipe.point = outcome.prefix` 与 `recipe.anchor_node = Some(outcome.node)`（`Arc::make_mut`，与 `browser.rs:922-924` 的先例同法）；本轮之后的 `Kernel::commit_branch` 因此以 `outcome.prefix` 为父。Turn 没有 Recipe（旧式非契约槽位）时返回 `Rejected("the in-flight round carries no recipe")`。`Turn` 定义在 crate 根，字段对同 crate 的 `archive_host` 可见，不需要给 `prompt.rs` / `lib.rs` 加公开写入口。
- `Kernel::retarget_prompt_from(h, outcome.prefix.clone(), Some(outcome.node))` 只改 **slot 的** `Recipe`（供以后发射的轮次用），**不会**改已取出的在途 `Turn`；两者必须都做。顺序与 follow 两种情况见 §9.3 / §9.5。
- `turn_prefix(turn)` 读在途 `Turn` 当前的 `recipe.point`（测试与诊断用）。

### 3.3 异步写入、读己之写与事件

| 入口 | 语义 |
|---|---|
| `commit(trigger, point) -> Result<(), Error>` | 把内核提交的分支点经 `SqlSource::enqueue` 交给 `Writer` 并记该 Trigger 的 Pending 头。立即返回；队列满（`WRITE_QUEUE = 256`）返回 `Rejected`，写入线程已停返回 `QueryFailed`（低层调用方必须显式处理，不静默丢点）。正式 Host 的模型轮遇 alive-but-full writer 不走本拒绝：`commit_backpressure()` 让整轮保留 Committed 待重试，见 §14.2 Round91。 |
| `save(trigger, &point) -> Result<i64, Error>` | 同步保存点并设置头（初始前缀 / 宿主根）。常规轮次提交用 `commit`。 |
| `await_writes(deadline: Duration) -> bool` | 有界读己之写屏障。已追平立即 `true`；否则在主机的单槽里至多起一个 `archive-host-writes` 辅助线程等 `Writer::wait_visible()`，调用线程至多等 `deadline`；成功后再经 `SqlSource::barrier` 记账，使 `caught_up` 与 `text_for_now` 看到覆盖。超时/写入线程失败/无法启动线程为 `false`。 |
| `caught_up() -> bool` | 不阻塞：本 host 经 `commit` 入队的点是否都已被屏障确认。未接归档或有未追平写入为 `false`。 |
| `drain_events() -> Vec<ArchiveEvent>` | 取走自上次调用以来保留的事件。只有成功编辑记录 `ArchiveEvent::Edited { trigger, node, branch, source, actor, prefix_items }`；所有失败与拒绝都不记录事件。日志是**有界**的：最多保留最近 `EVENT_LOG_CAPACITY = 256` 条，未被取走就被更新的编辑挤出的事件计入累计的 `dropped_events()`，不是静默丢失。 |

要点：`SqlSource::caught_up` 的 `covered` 只在 `barrier` 或 `text_for_fresh` 成功后更新，因此 `await_writes` 成功后必须调用 `barrier`；仅 `Writer::visible()` 前进不会让 `text_for_now` 改口。`query(..., budget>0)` 走 `text_for_fresh`，成功后同样会把 `caught_up` 置真。

`Writer` 是单写者、失败即停（`Unavailable`）：如果写入批次因锁冲突失败（例如 WAL 下另一连接持写锁导致 `save_batch` 先读后写升级立刻 `DatabaseBusy`），之后 `await_writes` 一直 `false`、查询一直 `not yet visible`，不会伪装成旧值。测试用慢插入触发器制造“写入进行中”，不抢写锁。

**Phase19 本地候选：新宿主归档的 SQLite 页大小。** `ArchiveHost::open` 新建持久库与 `ArchiveHost::ephemeral` 新建宿主临时库时，在首个 schema 前设置 `PRAGMA page_size=32768`（32 KiB）；`Archive::open` / `Archive::open_temporary` 低层入口和 `ArchiveHost::ephemeral_limited` 测试夹具保留 SQLite 默认 4 KiB，因此以页计数的上限/回滚夹具字节语义不变。SQLite 对已有非空数据库忽略该 pragma，旧持久归档继续使用原有页大小，无需迁移、不改 schema、节点 ID、事务顺序、WAL/同步级别或恢复逻辑；只是新库使用更大的 B-tree/overflow 页，减少首个约4.78 MiB 图像历史 payload 的溢出页和 WAL 账本开销。ad42302 + 临时 Phase17 cache 的零间隔 N1000 ABBA2 实测（每模式2 baseline+2 candidate，各2000行全committed）：ephemeral 32 KiB 新库 mean 429.44→332.38µs（−22.6%）、P99.9 4.091→1.608ms、极端 max 95.433→3.657ms；持久新库 mean 395.98→289.87µs（−26.8%）、P99.9 7.715→1.273ms、max 107.986→3.358ms（新库文件5,025,792→5,636,096B，页面仍32 KiB）；不改 `WRITE_QUEUE=256` / `WRITER_BATCH=32` / 同步设置。旧4 KiB库保持旧页大小，收益仅适用于新库；已打开旧库不会自动迁移。


`await_writes` 的单槽与并发边界见 §7 和 §10.2。

## 4. 错误分类

`archive_host::Error`（实现 `Display` + `std::error::Error`）：

| 变体 | 触发 | `Display` |
|---|---|---|
| `NoArchive` | 未接归档时调用 `edit`/`save`/`commit`/`sql_query`/`prefix`/`branch_of`/`set_head`/`open_connection`/`attach_harness` | `no archive is wired into this host` |
| `NotAuthorized` | ACL 拒绝（`history::Error::Denied`、`select_as` 拒绝、可读集为空、无有效 Principal）；非宿主对不存在的源/`into` 节点也走这里 | `not authorized` |
| `UnknownNode(id)` | 可信宿主调用 `edit` 时给出不存在的源节点或 `into` 目标；以及 `set_head`/`prefix`/`branch_of` 的显式节点不存在。**非宿主调用 `edit` 时源/目标不存在一律 `NotAuthorized`**（先按 ACL 检查授权覆盖，再谈存在性），不会得到 `UnknownNode` | `unknown archive node {id}` |
| `NotWired(reason)` | 不直接从 `edit`/`commit` 返回；由 `Error::from_sql_text(&SqlText::NotWired(reason))` 构造，供宿主把 `query` 的未接归档/未注册 Program/块位置不存在归入统一错误类型 | `not wired: {reason}` |
| `QueryFailed(message)` | 打开/读写归档失败、SQL 执行失败、写入线程已停；`message` 是裸原因 | `query failed: {message}` |
| `Rejected(reason)` | 空意图、计数越界、项数不够、`system`/`developer` 受保护、工具调用配对拆散、无可见映射头、在途 Turn 无 Recipe、SQL 绑定/长度非法、查询预算、写入队列满、`Invalid`/`Limit` | `rejected: {reason}` |

`history::Error` → `Error`：`Denied → NotAuthorized`；`Protected → Rejected(…protected…)`；`Unpaired → Rejected(…together…)`；`Invalid → Rejected(…)`；`Limit → Rejected(…)`；`Unavailable → QueryFailed("archive unavailable")`；`Sql(e) → QueryFailed(e.to_string())`；`Json(e) → QueryFailed("archive encoding failed: …")`。`QueryFailed` 只存裸原因，`Display` 加一次 `query failed: `，不会出现双前缀。

`SqlText` 四态与 `Error` 的对应（`Error::from_sql_text`）：

| `SqlText` | `state()` | 文本前缀 | `from_sql_text` |
|---|---|---|---|
| `Rows { text, truncated }` | `Rows` | `[sql] rows: N…` | `None`（成功） |
| `Empty` | `Empty` | `[sql] empty` | `None`（成功） |
| `NotWired(reason)` | `NotWired` | `[sql] not-wired: {reason}` | `Some(NotWired(reason))` |
| `Failed("not authorized")` | `Failed` | `[sql] failed: not authorized` | `Some(NotAuthorized)` |
| `Failed("not yet visible")` | `Failed` | `[sql] failed: not yet visible` | `None`（可重试的临时可见性状态，不是终态错误） |
| `Failed("query failed: …")` | `Failed` | `[sql] failed: query failed: …` | `Some(QueryFailed(裸原因))` |
| `Failed("query budget exceeded" / "invalid query")` | `Failed` | `[sql] failed: …` | `Some(Rejected(message))` |

“尚未可见”不在 `Error` 六类里；`await_writes`/`caught_up` 用 `bool` 报告期限是否已到。

## 5. 与上下文预算的关系

编辑不改写内核或预算模块。`EditOutcome.prefix` 是新的完整前缀（`Archive::load(node)`，根自包含，`delta` 为全部项）：

1. 宿主把 `prefix` 装回配方（`retarget_prompt_from` + `rebase_turn`）后，`assembly` 的 `history_shape(recipe)` 沿 `CachePoint::parent()` 展开，看到新根及其 `delta`；旧前缀的展开不受影响。
2. `budget::estimate` 按既有公式计算新路径。`Delete` 减少项数/长度时估计随之下降；`Edit` 改变内容或项数时估计随之变化。超出上下文窗口时 `assembly` 走既有规则：记录 `Degradation::CompactionDeferred`，可降级的只有本轮后缀，仍然超出则 `AssemblyError::OverBudget { over_by, fixed_tokens, blockers }`——**不静默截断前缀**。
3. `ArchiveHost` 自身从不裁剪 `prefix`：`outcome.prefix` 的项就是 `edit_as` 发布的结果。

**硬前置（宿主接线必须先改 `host/assembly.rs::item_of`）**：`history::edit_as` 的整项替换产物是 `{"role":"user","content":"<字符串>"}`，而当前 `host/assembly.rs::item_of`（832–873 行）只读数组形式的 `content`（`input_text` 等）、`arguments`、`output`，**字符串 `content` 不计文本 token**。不补这一分支，超长的整项 `Edit` 在真实宿主会被低估为“未超预算”。

必须补的分支（与 `item_of` 中 `value["content"].as_array()` 同级）：

```rust
} else if let Some(text) = value["content"].as_str() {
    parts.push(Part::Text(text.to_owned()));
}
```

测试 `the_budget_assertion_pins_the_required_string_content_item_rule` 同时固定了两边：
- 按**当前** `assembly::item_of` 的逐行语义（测试内 `item_of_current_assembly`）估算，4000 字符替换的 `{"role":"user","content":"…"}` 文本 token 为 0、`fits == true`（低估）；
- 按补上字符串分支后的语义（`item_of_wired`）估算，`fits == false`、`over_tokens > 0`，且与数组形式 `{"content":[{"type":"input_text","text":…}]}` 的估算相等。
`edits_change_the_prefix_length_and_over_budget_is_reported_not_truncated` 在该“补丁后语义”下验证 Edit 增长前缀超预算、前缀文本完整保留、Delete 缩短后估计下降并重新适配。宿主接线后应加一条走真实 `assemble` 的宿主级测试，断言上述 4000 字符 Edit 得到 `OverBudget` 而不是 `fits`。

## 6. 与 `Harness`、历史锚点、`context.rewind_gate` 的边界

- `context.rewind_gate` 是内核在**绑定节点前缀**时（`new C<id>`、`set Tn context.anchor` 等）按累计量裁剪前缀的门禁，裁剪并保存新根的是 `Harness` / 内核（见 `docs/KERNEL.md` §2.1.1）。本模块不做锚点解析、不裁剪。
- 宿主用 `Kernel::retarget_prompt_from(h, outcome.prefix.clone(), Some(outcome.node))` 把编辑结果设为生效前缀，内核会在 slot 配方上记 `anchor_node = outcome.node`。**从此以后该 Trigger 的节点派生命令（`tg new C<id>` / `new self` 等走 `check_inherited`/`from_round` 的创建）会查 `Harness` 的归档**：`Harness` 没有归档时 `History::access` 返回 `AnchorRefusal::NoArchive`，`node_outcome` 映射成 `Denied`，原先能过的 `tg new` 会变成被拒。因此宿主必须在启动时让 `Harness` 持有**同一个数据库**的归档连接：
  - 磁盘归档：`ArchiveHost::attach_harness(&mut harness)`（或自己 `Archive::open(location)` 后 `harness.set_archive(Some(archive))`），与 `ArchiveHost::open(path)` 指向同一文件；
  - 私有临时文件归档：`in_memory()` 的路径是每 Host 唯一的，必须用 `ArchiveHost::open_connection()` / `attach_harness()` 才能连到同一个库（并获得同一清理 guard）；直接 `Archive::open(":memory:")` 或另写路径都不是同一个库。不要依赖 shared-cache 内存 URI：无 WAL 时的表锁是 W6-r4 修复的 P0 根因。
  - **顺序**：`Host::new` 构造 `Harness` 之后、注册 Trigger / 任何 `tg` 命令 / 任何 `host_prefix` 之前调用一次；`Harness::set_archive` 返回被替换的旧归档（首次为 `None`）。
- **清除级别同步**：`ArchiveHost` 的默认 clearance 为 0，`Harness::set_clearance(h, n)` 不会自动传给 `ArchiveHost`。宿主应提供统一 setter（例如 `Host::set_clearance(&mut self, h, n)`，同时调 `self.archive.set_clearance(h, n)` 与 `self.harness.set_clearance(h, n)`），不要只调一边。节点被 `Archive::label` 标了 clearance>0 后，`ArchiveHost` 的 `edit`/`sql_query`/`query` 会按 `ArchiveHost` 的 clearance 判权，`Harness` 的节点锚点按 `Harness` 的 clearance 判权；两边不一致时会出现“一边能编辑、一边 `tg new C<id>` 被拒”。
- `Harness` 挂上同一归档后，`tg new C<id>` 的 ACL 走 `history` 的 `may_read`/分支规则，与 `ArchiveHost` 看到的节点与分支必须同源；若宿主把 `ArchiveHost` 换成另一份库，`Harness` 也必须同步换成同一份（`attach_harness` 重新调用）。
- 若 `harness.rs` 不能改：本模块已提供 `attach_harness`/`open_connection`，不需要改 `harness.rs`；`Harness::set_archive` 与 `set_clearance` 已存在且公开。宿主侧只需在 `host/mod.rs` 调用它们并加统一 setter。

## 7. 不变量与并发

- 单写者：所有同步写入（`save`、`edit`；`sql_query`/`query` 只读）走 `archive` 连接；异步批次走 `Writer` 自己的连接。SQLite WAL + 5 秒 busy timeout 让其它连接在写入时可读。
- `edit` 非宿主先查 `Archive::authorized(&who, Verb::Edit)`（以及 `into` 的 `Verb::Write`）做授权覆盖预检；只读 grants 与检查点 id，不读内容。无权者（无论节点是否存在）得到 `NotAuthorized`，不泄露存在性。真正的写授权仍在 `edit_as → authorize` 内做（源节点 `edit`、来源链全字段 `read`、目标分支 `write`），在读取内容之前完成。被拒时不写节点/索引/授权/事件。
- `query` 的 `SqlSource` 身份闭包共享 `identities`；`set_principal` / `set_clearance` 用互斥表，随时可改（下一轮生效）。
- `await_writes` 的单槽：`ArchiveHost` 内部有 `wait_slot = (Mutex<WaitSlot>, Condvar)`，同一时刻至多一个 `archive-host-writes` 辅助线程。并发调用者在自己的 deadline 内等这个槽，不会各自新建线程；超时留下的那个线程结束后清槽并唤醒等待者。这样高频轮询/超时不会累积线程。
- **期限边界**：辅助线程 `Writer::wait_visible()` 返回后，主调用线程调用 `SqlSource::barrier(writer)` 记账；`barrier` 会等待它调用时**所有**已入队的点。若另一个线程恰在此窗口调用 `commit` 入队了更慢的点，`barrier` 也会等它，本次 `await_writes` 可能超过 `deadline`。宿主正常用法是在同一个等待/驱动线程上顺序执行 `commit` 与 `await_writes`（或保证 `await_writes` 期间没有并发 `commit`），此时待写集合不会增长，期限严格成立；`SqlSource` 没有公开“只覆盖某目标版本”的入口，无法在 `archive_host` 内消除这个窗口。不要在调度线程上调用 `await_writes`。
- `close` 会等写入线程与仍在等 `wait_visible()` 的辅助线程松手（有界 5 秒）后 `finish`。

### 严格真实前缀、编辑屏障与并发提交

- **commit parent 等于该轮实际请求的前缀。** `llm::commit` 的 `commit_branch` 以本轮 `recipe.point`（实际请求/装配使用的不可变前缀）为父；宿主不会在提交时把已固定的 suffix/output 重挂到另一个更新的 head 上。没有 completion-order 融合/乐观序列化，未来轮不会把未实际见过的并发输出当作自己的历史。供应商缓存命中仍只来自真实回执。
- **`context.follow=true` 的周期模型 Trigger 是 leader 依赖链；`max_inflight` 仍是在途硬上限。** 正常周期路径不会从同一未提交 base 并起第二个 follow=true 普通轮：leader 提交/终止前，后续 tick 按 `schedule.missed` 记入 `trigger.tick` 账本（skip 可见丢弃、coalesce 只留一个最新 trailing pending、catch_up 保留有界原 due owed），每 pass 最多起一个 owed/trailing；条件解除后下一轮从新 mapped head 组装并实际包含 leader 输出。已达上限的 tick 不再静默蒸发，`fired/skipped/coalesced/owed/pending` 守恒；全局准入拒绝仍保持 due 并重试，耗尽的是 opportunity/validity 预算，不能靠 target 续命。
- **保留的 fail-closed 精确 head 检查。** 非周期事件在途重叠、编辑屏障、set_head/恢复选择或意外外部分支仍可能在 head 已推进后到达 commit；此时旧 base 即使仍是祖先也不得作为 follow=true 普通轮提交，必须 stale abort（原因含 `archive commit conflict: stale archive commit: follow=true base point is not the exact current archive head`），不创建 kernel branch、不覆盖 winner、不与 winner 融合、不重放该轮效果或把迟到输出写入 head。已经实际派发/应用的效果按 HOST-LLM 语义保留、永不重放；提交失败只拒绝归档输出/推进，不撤回已应用动作。显式 `schedule.max_inflight: 1` 仍是最强的单轮形式，但不再是默认 follow=true 周期的唯一安全写法。
- **何时要求精确相等。** 普通 follow=true 轮只有在它开始后 mapped head 被其他提交/编辑推进（`head_version`/`edit_epoch` 改变）时才进入该检查；正常情况下串行 follow 轮（base 已是当前 head）、`rewind_after` 后无并发推进的下一轮、archive reload/retry 不受影响。检查发生在原地 `turn.take()` 之前，stale 轮不会被部分提交。若 base 仍在当前 head 的祖先链上但并非当前 head 本身，也不再把它当作可提交的 follow=true sibling。
- **编辑/恢复屏障。** `save`、模型/宿主 `edit`、`set_head`（含恢复/context.edit）都会 bump `edit_epoch` 与 `head_version`。`edit_epoch` 改变后，任何 follow 值的普通旧轮都必须与本轮 `recipe.point` **精确等于**当前 mapped head（编辑轮已由 `rebase_turn` 指向 outcome node，故通过）；祖先 base 老轮被 stale abort（`base point is not the exact current edited head`），不会覆盖显式选择的 descendant/编辑节点。
- **`context.follow=false` 的显式分叉边界。** 这类轮不调 `retarget_prompt`：每轮从固定的锚点前缀发出，提交节点以该锚点为父，**彼此是有意保留的 sibling branches**；mapped `head` 指向最近提交的那个 sibling（不是一条沿输出推进的线性转录），旧 sibling 仍作为不可变分支留在 archive，不进当前 head 链。它们不受 follow=true 的“必须精确当前 head”检查，因此同锚点的并发/顺序 follow=false 轮可各自提交 sibling 并移动 mapped head 指针，这不是独立并发提交/自动合并已经受全面支持的声明；如果锚点已不是当前 head 的祖先（例如显式编辑/其他分支/恢复改变了 head），仍会按原 `commit_conflict`/`edit` barrier stale abort。需要确定性的多轮独立结果时不要依赖 mapped head 汇总 follow=false 输出。

## 8. 模型 `Sql` 与 `Edit` 的语义对照（回执）

| 模型意图 | 宿主调用 | 成功回执建议 |
|---|---|---|
| `IntentKind::Sql { query, args }` | `archive.sql_query(&round_ref, &query, &args)` | `Ok(text)` → `round.tool_result(queued, json!({"state": format!("{:?}", text.state()), "text": text.text()}))`；`Err(e)` → `round.refuse(queued, &e.to_string())` |
| `IntentKind::Edit(ops)` | `archive.edit(&round_ref, &converted_ops)`，随后 `ArchiveHost::rebase_turn(turn, &outcome)` 与 `kernel.retarget_prompt_from(...)`（见 9.3） | `Ok(outcome)` → `round.tool_result(queued, json!({"node": outcome.node, "branch": outcome.branch, "prefix_items": outcome.prefix_items, "rebranched": outcome.rebranched()}))`；`Err(e)` → `round.refuse(queued, &e.to_string())` |

`Keep` / `Delete` / `Edit` 都是对当前检查点的整项编辑算子；只含 `Keep` 的意图把当前内容固定为新检查点。拒绝原因通过 `e.to_string()` 进入工具回执与 `intent.refused`，文本可区分：`not authorized`、`unknown archive node N`、`not wired: …`、`query failed: …`、`rejected: …`。

## 9. 宿主接线指南（由宿主负责人改；本任务未改 `host/**`）

### 9.0 必须按顺序完成的清单

1. `host/config.rs` + `docs/CONFIG.md`：放行 `sql:<name>` 块并加入 SQL Program 定义来源（§9.2，**S2**；不做则 `query` 的 SQL 块路径不可达）。
2. `host/mod.rs`：`Host` 增加 `archive: ArchiveHost`；启动时按配置建 `ArchiveHost`、注册 SQL Program、**`attach_harness` 挂同一归档**、建立 clearance 统一 setter（§9.1、§6 **S1**）。
3. `host/mod.rs::Host::register`：用**同一个 `Arc<CachePoint>`** 先 `archive.save(Some(handle), &point)` 再 `bind_config_prompt(handle, point)`（§9.1）。
4. `host/intents.rs::apply_turn`：`Edit`/`Sql` 分支；`Edit` 成功必须 `rebase_turn` + `retarget_prompt_from`（§9.3 **B1**）。
5. `host/assembly.rs`：`text_block` 两个调用点传 `turn` 并接 `query`；`item_of` 补字符串 `content`（§9.4、§5 **D5** 硬前置）。
6. `host/llm.rs::commit`：`commit_branch → archive.commit → follow 时 retarget_prompt`；下一轮组装前 `await_writes`；缓存键/失效落到编辑节点（§9.5 **B1/D9**）。
7. 按 §11 加宿主级集成测试：同轮 `Edit → commit →` 下一轮前缀与归档头、`follow=false`、`tg new`（挂 Harness 后）、`sql:` 块走 `query`。

### 9.1 `host/mod.rs`

1. `Host` 增加字段 `archive: ArchiveHost`（没有归档时用 `ArchiveHost::unwired()`），提供 `archive() -> &ArchiveHost` / `archive_mut(&mut self) -> &mut ArchiveHost`（命名可随代码风格）。
2. 启动（`Host::new`，约 450–470 行构造 `harness: Harness::new(kernel)` 之后）：
   - 归档来源：`HostConfig` 目前没有归档路径字段；宿主可先固定 `ArchiveHost::open(path)`/`in_memory()`，或新增 `HostConfig` 字段（需同步 `FIELDS` 与 `docs/CONFIG.md` 字段表，见 §9.2 同样流程）；或由 `HostDeps` 注入。无论哪种，未配置时用 `ArchiveHost::unwired()`。
   - 若 `HostConfig` 定义了 SQL Programs（§9.2），此时逐项 `Program::new(&draft.query)` → `with_bindings(draft.bindings)` → `nodes` 有值时 `over_nodes(nodes)` → `archive.register(&name, program)`；任何 `Reject` 都应作为启动配置错误（与其它配置校验同样处理），不要静默跳过。若选择 `HostDeps` 注入 `Vec<(String, sql_source::Program)>`，在 `HostDeps`（mod.rs 约 187–202 行）加字段并在 `Host::new` 里逐个 `register`。
   - `let mut harness = Harness::new(kernel); archive.attach_harness(&mut harness)?;`（失败则启动失败）。这一步让 `tg new C<id>` / `context.anchor: "node:<id>"` 能查到同一个库；未挂归档时模型一旦编辑（`anchor_node` 被设置），后续 `tg new` 会因 `NoArchive` 被 `Denied`。内存归档必须走 `attach_harness`/`open_connection`，不能另开 `:memory:`。
   - 清除级别：在 `Host` 上提供 `set_clearance(&mut self, h: Handle, n: u8)` 同时调 `self.archive.set_clearance(h, n)` 与 `self.harness.set_clearance(h, n)`；`Host` 初始配置里若给某些 Trigger 设了 clearance，也走同一个 setter。全仓目前生产代码没有 `Harness::set_clearance` 调用点，宿主接入 `tg`/权限时应把 setter 作为唯一入口。`set_principal` 仅当宿主需要覆盖句柄推导身份时调用（例如把某个系统 Trigger 设为 `Principal::host()`）。
3. `Host::register`（约 748–764 行）——初始前缀的**同一个 Arc**：
   当前代码：
   ```rust
   if assembly::is_model(&config)
       && let Some(point) = assembly::prefix(&config)
   {
       self.harness.kernel_mut().bind_config_prompt(handle, point);
   }
   ```
   改为先保存再绑定，保存与绑定必须是同一个 `Arc`：
   ```rust
   if assembly::is_model(&config)
       && let Some(point) = assembly::prefix(&config)
   {
       // The archive stamps this exact Arc's `storage` with (key, node id).
       // Binding a different equal-valued Arc would make the first commit
       // re-save the whole initial prefix as a second root.
       let _ = self.archive.save(Some(handle), &point);
       self.harness.kernel_mut().bind_config_prompt(handle, point);
   }
   ```
   `ArchiveHost::save` 失败（如未接归档时的 `NoArchive`）可以忽略还是映射成 `RegisterError` 由宿主决定；但**已接归档时必须成功**，否则该 handle 没有初始归档头，首个 `Edit` 会 `Rejected("no visible checkpoint is mapped to this round")`。`save` 的节点成为该 Trigger 的 `head`；首次 `commit` 的子节点 `parent` 指向它，不会重复保存。
4. 下一轮组装前追平写入：在宿主的等待/驱动路径（不在内核调度回调里）对即将发射模型轮或即将组装的 Trigger 调用 `archive.await_writes(timeout)`（见 §9.5）。

### 9.2 `host/config.rs` 与 `docs/CONFIG.md`：放行 `sql:` 块并给出 Program 定义来源（S2）

现状：`host/config.rs:2031–2036` 对所有 `source.starts_with("sql:")` 报 `this host runs no SQL programs, so a `sql:` block has nothing to read`；`HostConfig` 没有 Program 定义字段，`HostDeps` 也没有 SQL Program 来源；回归测试 `input_blocks_must_name_programs_this_host_runs`（约 2279–2291 行）用 `("sql:daily", "runs no SQL programs")` 锁定该拒绝；`docs/CONFIG.md:160, 381` 也写着不支持。**不先改这里，`ArchiveHost::query` 的 SQL 块路径在真实宿主永远不可达**（只有 `IntentKind::Sql → sql_query` 能工作）。

推荐改动（具体到字段）：

1. `kernel/src/host/config.rs`：
   - 新增配置类型（放在 `ProgramsConfig` 附近均可）：
     ```rust
     /// Named read-only SQL Programs for `input.blocks[].source = "sql:<name>"`.
     #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
     #[serde(default, deny_unknown_fields)]
     pub struct SqlProgramsConfig {
         pub programs: BTreeMap<String, SqlProgramConfig>,
     }

     #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
     #[serde(default, deny_unknown_fields)]
     pub struct SqlProgramConfig {
         /// Query text passed to `sql_source::Program::new` (1..=8192 bytes).
         pub query: String,
         /// Text bindings for `?1`, `?2`, ... (at most 64).
         pub bindings: Vec<String>,
         /// Optional explicit node scope (`Program::over_nodes`, 1..=4096 nodes);
         /// `None` is `NodeScope::Visible` (whatever the caller may read).
         pub nodes: Option<Vec<i64>>,
     }
     ```
   - `HostConfig`（约 62–87 行）加 `#[serde(default)] pub sql_programs: SqlProgramsConfig`（`deny_unknown_fields` 下 JSON 节名就是 `"sql_programs"`；若想叫 `"sql"` 可用 `#[serde(rename = "sql")]`，二选一并写进文档）。
   - `FIELDS`（约 833 行起的字段表）补 `sql_programs`、`sql_programs.programs` 及每个子字段的 `FieldDoc`（`path`/`kind`/`default`/说明，按现有表的 `Kind` 选字符串/数组/对象等）；否则 `the_field_table_matches_the_document` 与 `the_field_table_is_sorted_and_unique` 会失败。
   - 校验 `HostConfig::resolve`（约 2018–2037 行）把 `else if source.starts_with("sql:")` 的拒绝换成：
     ```rust
     } else if let Some(name) = source.strip_prefix("sql:") {
         // Same naming rule as `SqlSource::register` (1..=124 bytes, [A-Za-z0-9_]).
         if name.is_empty() || name.len() > 124 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
             errors.push(ConfigError::new(path, "expected `sql:<name>` with an ASCII identifier of at most 124 bytes"));
         } else if let Some(draft) = sql_programs.programs.get(name) {
             // Validate at resolve time by building the same Program the host will register.
             match sql_source::Program::new(&draft.query)
                 .and_then(|p| p.with_bindings(&draft.bindings.iter().map(String::as_str).collect::<Vec<_>>()))
                 .and_then(|p| match &draft.nodes {
                     Some(nodes) => p.over_nodes(nodes),
                     None => Ok(p),
                 }) {
                 Ok(_) => {}
                 Err(why) => errors.push(ConfigError::new(
                     format!("{base}.input.blocks[{position}].source"),
                     format!("sql program `{name}` is invalid: {why}"),
                 )),
             }
         } else {
             errors.push(ConfigError::new(path, format!("sql program `{name}` is not defined under sql_programs")));
         }
     }
     ```
     （`resolve` 里需要拿到已解析的 `host.sql_programs`；`HostConfig::resolve` 已解析各节，按现有 `section(...)` 方式取。）
   - 回归测试：`input_blocks_must_name_programs_this_host_runs` 中把 `("sql:daily", "runs no SQL programs")` 换成
     `("sql:daily", "not defined under sql_programs")` 并加一个带 `"sql_programs":{"programs":{"daily":{"query":"SELECT 1"}}}` 的正例、非法名字例（如 `sql:`、`sql:a-b`）、未定义名例；`docs/CONFIG.md` 的字段表 `<!-- fields:begin/end -->` 按 `FIELDS` 增补，并更新第 160 行“引用完整性”和第 381 行错误表（改为“`sql:<name>` 未在 `sql_programs` 定义 / Program 非法”）。
2. `host/mod.rs::Host::new`：读取 `config.sql_programs.programs`，按上面 §9.1 的步骤构造并 `archive.register(name, program)`；顺序在注册任何 Trigger 之前。
3. 备选（不想给 `HostConfig` 加字段时）：在 `HostDeps`（mod.rs 187–202 行）加 `pub sql_programs: Vec<(String, sql_source::Program)>`（或 `BTreeMap`）；`config.rs` 只校验 `sql:<name>` 的名字格式、不要求定义存在（缺失时运行时由 `SqlSource` 返回 `SqlText::NotWired("no SQL Program named <name> is registered")`）；`Host::new` 注册 `HostDeps.sql_programs`；`docs/CONFIG.md` 第 160/381 行同步。代价是拼写错误到运行时才报 NotWired 而不是配置错误，但能保留四态可观测。
4. 若本轮只接 `IntentKind::Sql`（`sql_query`）而不接 SQL 块：在 `host/config.rs` 仍保持拒绝 `sql:` 的前提下，§9.3 的 `Sql` 意图分支和 §9.1 的 `attach_harness` 可先做；§9.4 的 `text_block` 改动可留到做 S2 时一起。不要在配置仍拒绝 `sql:` 时宣称 SQL 块四态已可达。

### 9.3 `host/intents.rs::apply_turn`（B1 的修复步骤）

`apply_turn(host, round, turn, queued, now)`（约 49–86 行）拿到的是本轮**在途**的 `&mut Turn`（`dispatch` 对 `Edit`/`Sql` 已走 `Sealed::Turn` → `with_turn` 取出的 Turn）。当前 70–72 行：

```rust
IntentKind::Edit(_) | IntentKind::Sql { .. } => {
    round.refuse(queued, "no context archive is wired into this host");
}
```

替换为按以下顺序执行（伪代码按现有 API 写，`Host` 的访问器名按 §9.1）：

```rust
IntentKind::Edit(ops) => {
    let round_ref = RoundRef::mapped(round.source, turn.ring());
    let ops: Vec<archive_host::EditOp> = ops.iter().map(archive_host::EditOp::from).collect();
    match host.archive_mut().edit(&round_ref, &ops) {
        Ok(outcome) => {
            // 1. Rebase the IN-FLIGHT turn this round will commit (B1).
            //    Without this, commit_branch uses the old prefix as parent.
            if let Err(error) = ArchiveHost::rebase_turn(turn, &outcome) {
                round.refuse(queued, &error.to_string());
                return;
            }
            // 2. Move the slot's recipe for FUTURE rounds and record the
            //    edit node as the origin of the new prefix.
            let moved = host.kernel_mut().retarget_prompt_from(
                round.source,
                outcome.prefix.clone(),
                Some(outcome.node),
            );
            // `retarget_prompt_from` is best-effort (false when the slot has
            // no recipe / lacks FIRE). The archive edit already succeeded;
            // report the receipt either way, and log `moved == false`.
            round.tool_result(queued, json!({
                "node": outcome.node,
                "branch": outcome.branch,
                "prefix_items": outcome.prefix_items,
                "rebranched": outcome.rebranched(),
                "moved": moved,
            }));
        }
        Err(error) => round.refuse(queued, &error.to_string()),
    }
}
IntentKind::Sql { query, args } => {
    let round_ref = RoundRef::mapped(round.source, turn.ring());
    match host.archive().sql_query(&round_ref, &query, &args) {
        Ok(text) => round.tool_result(
            queued,
            json!({"state": format!("{:?}", text.state()), "text": text.text()}),
        ),
        Err(error) => round.refuse(queued, &error.to_string()),
    }
}
```

说明：

- **为什么两步都要**：`retarget_prompt_from` 对 `slots[h.slot].recipe` 做 `Arc::make_mut`；`Turn.recipe` 是从 slot 克隆的另一份 `Arc`（引用计数 ≥2），它不会跟着变。只调 `retarget_prompt_from` 时，本轮 `commit_branch` 仍以旧前缀为父：`archive.commit` 会把头盖回旧分支节点；默认 `follow=true` 时 `llm::commit` 的 `retarget_prompt(round.source, point)` 又把 slot 指回旧分支 → 模型收到 Edit 成功，下一轮却回到编辑前，编辑节点被孤立。先 `ArchiveHost::rebase_turn(turn, &outcome)` 后，本轮的 `point` 以编辑节点 E 为父；`retarget_prompt_from` 同时让 slot 的下一轮也从 E 出发。
- 同一轮多条 `Edit`：第一条把 `ArchiveHost` 映射头推进到 E1，第二条 `RoundRef::mapped` 取到 E1 作为源，生成 E2；`rebase_turn` 把在途 Turn 改为 E2，`retarget_prompt_from` 把 slot 改为 E2；提交点 C 的父是 E2，E2 的 `edited_from=E1`，E1/E2 均保留。
- 轮次中止（`fail`/断流）：编辑已发布且 slot 已重定向，下一轮从 E 出发；在途 Turn 丢弃。若宿主希望“中止轮次的 Edit 回滚”，需要额外的归档回滚接口（`history` 没有提供）；当前语义是编辑即时生效。
- `RoundRef::mapped(round.source, turn.ring())` 取的是 `ArchiveHost` 的映射头。编辑发生时它应等于本轮实际前缀对应的节点：`Host::register` 已 `save` 初始前缀；上一轮 `llm::commit` 已 `archive.commit`；`await_writes` 已追平。**`context.follow = false` 且上一轮提交后**头可能是上一轮的提交 C，而 slot 实际前缀是该轮编辑的 E（见 §9.5 表）；此时宿主应为本轮传显式节点 `RoundRef::trigger(round.source, turn.ring(), node_of_round_prefix)`（或按 §9.5 在 follow=false 提交后 `set_head` 对齐）。

### 9.4 `host/assembly.rs`

1. `text_block`（约 1013–1052 行）签名加 `turn: &Turn`（或把需要的 `turn` 向下传），两个调用点都要改：
   - `assemble` 的 `resolve` 闭包（约 449–469 行，`Kind::Text => text_block(...)` 在 465 行；`turn` 在 419 行已是 `&Turn`——注意闭包内对 `turn` 的使用与 `kernel` 借用，按现有结构传即可）；
   - `degraded_request`（约 659 行 `Kind::Text => text_block(host, config, turn.source(), *feed, now)`，该函数已有 `turn: &Turn` 参数）。
2. `text_block` 的 `BlockKind::Sql` 分支（现 1049 行 `BlockKind::Sql | BlockKind::Program => String::new()`）改为：

   ```rust
   BlockKind::Sql => host
       .archive()
       .query(turn, SqlBlock::of(feed), Duration::ZERO)
       .text(),
   BlockKind::Program => String::new(), // program-feeds are wired elsewhere
   ```

   `SqlBlock::of(feed)` 会把 `sql` 块在 `input.blocks` 中的位置还原（带 signal offset 的 Feed 也能还原）。`PreparedInputs` 只承载 `Kind::Frames` 的预卷帧；SQL/收据/程序文本是 `Kind::Text`，由 `text_block` 同步产出。
3. “未接入”的呈现：`Host.archive` 为 `unwired()` 时 `query` 返回 `[sql] not-wired: no archive is wired into this host`（可区分的未接入）。若想保留旧基线“未接归档时该块贡献空串”，在 `text_block` 先判 `host.archive().is_wired()`，未接才返回 `String::new()`；不要吞掉已接归档时的 `NotWired`/`Failed` 文本。
4. 读己之写：`text_block` 在组装线程只用 `Duration::ZERO`；在组装前调用 `await_writes`（§9.5）。未追平时注入 `[sql] failed: not yet visible`，不会注入旧行。
5. **`item_of` 硬前置**：按 §5 在 `item_of`（832–873 行）补字符串 `content` 分支；不补则整项 `Edit` 的替换文本不计 token。补后加一条走真实 `assemble` 的 `OverBudget` 宿主级断言（§11）。
6. 预算报告：`assemble` 的 `history_shape(recipe)`（499 行）会沿新前缀 `CachePoint::parent()` 展开；`estimate` / `plan_compaction` 照常给出 `CompactionDeferred` / `OverBudget`；`ArchiveHost` 不截断前缀。

### 9.5 `host/llm.rs::commit`、追平与顺序

`commit`（约 907–961 行）在 `let branch = host.kernel_mut().commit_branch(&mut turn, delta);`（921 行）之后：

```rust
let branch = host.kernel_mut().commit_branch(&mut turn, delta);
if let Some(point) = branch.clone() {
    // Archive the committed point asynchronously; its node id becomes known
    // after await_writes. C.parent() is the (possibly edited) prefix this
    // Turn actually committed from (see rebase_turn).
    let _ = host.archive().commit(Some(round.source), point.clone());
    if follow {
        // context.follow = true: subsequent rounds advance along the newest
        // committed point (a child of the edit node if this round edited).
        let _ = host.kernel_mut().retarget_prompt(round.source, point);
    }
    // follow = false: do NOT retarget_prompt here; the slot keeps the
    // prefix it had (the edit node E, if this round edited).
}
```

- 仅当 `commit_branch` 返回 `Some(point)` 时调用 `archive.commit`。`commit_branch` 给新点标 `origin = (source, sequence, ring)`，`Archive::save` 记下 `trigger_id` / `run` / `turn_no` / `ring`。
- 下一轮组装前，在宿主等待/驱动路径（非内核调度回调）调用 `host.archive().await_writes(timeout)`。返回 `false` 时不要回退旧值：`query(..., ZERO)` 产出 `not yet visible`。若 `Host::next_wake_us` 已为“有提交要写”的轮次排程，可把“归档写入未追平”也视为可再次推进的宿主工作，下次再 `await_writes`；不要高频空转（同一时刻只有一个等待者线程，见 §7）。
- **follow=true 与 follow=false 的最终前缀 / 归档头**（前提：按 §9.3 在 Edit 时做了 `rebase_turn` + `retarget_prompt_from`）：

| `context.follow` | Edit 成功时（本轮） | 本轮 `commit` 后 | 下一轮 `Turn` 前缀 | `await_writes` 后的归档 `head` |
|---|---|---|---|---|
| `true`（默认） | 在途 Turn 与 slot 配方都指向编辑节点 E；`head = E` | `C = commit_branch`，`C.parent = E`；`archive.commit(C)`；`retarget_prompt(h, C)` | **C**（= E 的项 + 本轮后缀/输出增量）；`turn_prefix(next)` 与 `C` 同一 `Arc` | **C**（最新提交节点；`Archive::node(C).parent == Some(E)`；`chain(C) = [E, C]`） |
| `false` | 同样：在途 Turn 与 slot 都指向 E；`head = E`（Edit 是显式修改，仍生效并成为新的分叉基） | `C.parent = E`；`archive.commit(C)`；不调 `retarget_prompt` | **E**（仅编辑节点本身；本轮增量 C 不进入下一轮前缀）；`turn_prefix(next)` 与 `outcome.prefix` 同一 `Arc` | **C**（归档最近提交，是 E 的子节点）；与下一轮前缀 E 不同。若宿主让 `RoundRef::mapped` 继续作为 Edit 的定位方式，请在 `archive.commit` 追平后 `set_head(Some(round.source), outcome.node)`，或对 follow=false 的轮次始终传显式 `RoundRef::trigger(h, ring, node_of_round_prefix)` |

  `follow=false` 下若宿主根本不想让 Edit 生效，应在 `intents.rs` 拒绝该意图，而不是只跳过 `retarget_prompt_from`（否则归档已发布但前缀未动，回执会误导）。本指南采用“Edit 永远生效；`follow` 只决定提交后是否沿本轮提交点推进”。
- **归档头与分支**：编辑节点 E 是 `parent=NULL、edited_from=来源、edited_into=旧分支根`；提交点 C 以 E 为父，`Archive::chain(C) = [E, C]`，`branch_of(C) = E`（普通节点取 parent 链根）。旧节点仍在旧分支，旧前缀对象不变；E 记着 `edited_into=旧分支根`。这一结构与 `browser.rs` 的编辑后提交一致；R 的 branch grant 按 §10.7 第 7 条的覆盖关系继续覆盖 E 及 E 之后的提交点 C（`branch_of(C) = E` 不变）。
- **请求缓存（D9）**：仓库已有 `request_cache::AssemblyCache`，其键是 `request_cache::SegmentKey { kind: SegmentKind, version: u64, readers: Readable }`（`get(kind, version, readers)`；`SegmentKind::{System, History, Tools}`），`Segment::build` 按 `version` 缓存且不会核对内容。当前 `host/assembly.rs` 只在默认关闭的 opt-in 影子校验（`docs/REQUEST-ASSEMBLY.md` 第 10 节；历史版本按 `CachePoint` 的 `Arc` 身份分配，未切快路径）中调用它；真正接入时：
  - `SegmentKind::History` 的 `version` 必须由前缀身份决定（例如用归档节点号：普通提交点用其节点 id，编辑前缀用 `outcome.node`），不能只用 Trigger 配置版本或轮次号；否则编辑后的新内容会命中旧前缀的缓存条目。
  - `retarget_prompt_from` / `rebase_turn` 后若沿用旧 version 方案，必须在重定向处调用 `cache.invalidate(SegmentKind::History)`（或 `prune_to` 只保留当前链版本）；`cache` 的具体归属按 P1-F 的集成位置。
  - 旧前缀与旧缓存条目本身仍有效（不可变），只是不能服务给新分支；`outcome.prefix` 带 `(archive.key, outcome.node)` 存储标记，之后 `commit_branch` 的新点以它为父，`Archive::save` 只追加新点并挂到编辑节点下。

### 9.6 事件与观测（可选）

`ArchiveHost::drain_events()` 只记录成功编辑的 `ArchiveEvent::Edited { trigger, node, branch, source, actor, prefix_items }`，且只保留最近 256 条（`EVENT_LOG_CAPACITY`）；没有及时取走而被挤出的条数由 `dropped_events()` 累计上报，宿主可据此发现需要更勤地取事件。宿主当前没有自动 drain，故该上限保证常驻进程的编辑通知不会随轮数无界增长。被拒编辑没有 `ArchiveEvent`，由 `round.refuse` 走既有 `intent.refused`；`sql_query` 的四态通过工具回执/文本进入工具结果事件。`query` 的四态进入组装后的提示文本（见 §9.4）。

## 10. 已知限制与接口缺口

初版未改 `history.rs`、`sql_source.rs`、`harness.rs`、`host/**`，只用了公开接口；以下是当时与接入中遇到的边界（第 7 条所述的 history.rs ACL 不一致已修，其余仍适用）：

1. **没有公开的 `branch_of` / `locate`**：`ArchiveHost::branch_of` 用 `Archive::node(id)`（`edited_into`）与 `Archive::chain(id)[0]` 组合得出，结果与内部 `locate` 一致。
2. **`await_writes` 的期限窗口与 `Writer` 失败**：`Writer::wait_visible` 无超时参数，用单槽辅助线程 + `recv_timeout` 实现有界等待；单槽保证同一 host 至多一个等待线程，超时不累积。`SqlSource::barrier` 无“只覆盖到目标版本”的参数，若另一个线程在 `barrier` 前并发 `commit`，该次等待可能超过 `deadline`（§7）；宿主单线程顺序调用时严格有界。`Writer` 批次失败即停（如 WAL 下写锁升级 `DatabaseBusy`），之后一直 `await_writes == false`、查询 `not yet visible`；无恢复接口。
3. **`edit_as` 只返回新节点号**：`edited_into` / `edited_from` 与下一轮前缀需 `node()` + `load()` 再取；`ArchiveHost::edit` 已封装。`Archive` 没有删除节点/任意创建分支的公开入口；`Keep`/`Delete`/`Edit` 都是发布新节点（`history.rs` 没有独立 `keep_as`/`delete_as`，等价于 `edit_as([Keep])` / `edit_as([Delete])`）。`edit_field_as` 未暴露。
4. **整项替换的字符串 `content` 与预算**：`history::edit_as` 产出 `{"role":"user","content":"<字符串>"}`，当前 `assembly::item_of` 不计其文本 token；必须按 §5 补分支并加宿主级断言。本模块无法改 `assembly.rs`，测试用 `item_of_current_assembly` / `item_of_wired` 两种语义把缺口固定下来。
5. **`sql_query` 复制了 `sql_source.rs` 的私有渲染与拒绝判定**（约 65 行）：`sql_source.rs::render` / `render_bounded` / `floor_boundary`（约 760–820 行）↔ `archive_host::render_rows` / `render_bounded`；`sql_source.rs::HIDDEN_TABLES` / `denied`（约 743–754、828–838 行）↔ `archive_host::denied_surface`；`SqlSource` 的错误文本常量 `not authorized` / `not yet visible` / `query failed:` ↔ `Error::from_sql_text` 与 `query` 的匹配。当前行为一致，测试 `model_sql_rendering_matches_block_rendering_under_truncation_and_hidden_tables` 对照了 90 行截断、5000 字节单行截断与隐藏表 `payloads`；以后改 `sql_source` 的渲染/限额/措辞必须同步 `archive_host`（最好由 `sql_source` 公开 `render`/错误归类后删重复）。`query` 对 `Failed("not yet visible")` 的预算等待也靠该字符串匹配（`SqlSource` 常量私有）。
6. **`CachePoint::storage`、`Turn.recipe`、`harness::id` 是 `pub(crate)`**：`ArchiveHost` 必须在 `kernel` crate 内才能从已提交点读出节点 id、推导身份，以及在 `rebase_turn` 中改写在途 `Turn` 的配方点；若把模块移出 crate，需要 `Turn` 的前缀写回入口与 `CachePoint` 的存储标记访问接口。
7. **编辑分支上的连续读/编辑（原 O1 ACL 不一致，已修）**：`history.rs` 的 `find_at` 与 `cover`、`authorized`、`select_as` 使用同一覆盖关系；`find_write` 对实际落点分支 `branch_of(t)` 的覆盖根做匹配（见下）。一个节点可被多个 branch grant 覆盖：R 的 branch grant 覆盖 R→编辑节点 E（`edited_into=R`）→普通子节点 C（`parent=E`）→C 的后代；`branch_of(C)=E` 的 E 根 branch grant 也覆盖 E、C 及后代（`branch_of(E)=R` 不变，`grant(Scope::Branch, E)` 仍归一为 R；要登记 E 根的 branch grant 可传 `branch_of(C)=E` 的 C 等节点，存下的 `node=E`）。`authorized`、`may_read`、`load_for`、`select_as`、`edit_as`/`edit_field_as` 的 read/edit 现在对同一节点取全部覆盖授权的并集；`into=Some(t)` 的 `write` 按实际落点分支 `branch_of(t)` 的覆盖根匹配（先 `locate(t)` 取规范分支 `branch`，再对 `branch` 求 `up(branch)`，其 `up` 包含该分支的祖先 root）：只持 R 的 Branch Read+Edit 的非宿主 T1，经 `edit_as(T1, R, None, …)` 得到 E、以 E 为父提交 C 后仍可读/编辑 C；对 C 继续 `edit_as(T1, C, None, …)` 得到的新编辑节点（`edited_into=E`）及其后续提交同样可用；`ArchiveHost` 默认连续编辑不再需要绕道根部。`branch_of` 与 `grant` 的规范化/持久化布局未改，旧 workaround（提交后登记或已有的 E 根 branch grant）仍授权 E/C/后代。仍存边界：Read/Edit 的 branch 授权只向下覆盖所存分支根的 `parent` 后代及 `edited_into` 指向覆盖内节点的编辑（再递归），不反向覆盖祖先或兄弟分支；write 也不因某个 branch Write 覆盖 `target` 节点本身就授权 `into=Some(target)`：落点分支是 `branch_of(target)`，必须匹配覆盖该落点分支的 Write grant（例如 `into=Some(C)`（`branch_of(C)=E`）可由 E 根或 R 根 Write 放行，而 `into=Some(E)`（`branch_of(E)=R`）只能由覆盖 R 的 Write 放行，E 根 Write 被拒，`ArchiveHost::edit` 也拒绝）；node 授权（含发布时派生给创作者的 node 级 Read/Edit）只覆盖确切实体节点，不扩到其子节点；clearance、content_classes、限字段 Read 仍是独立门槛（限字段 Read 不使 `may_read` 为真、不放行 `edit_as`；多条覆盖授权取并集时任一不限字段者胜）；撤销覆盖根后相应覆盖立即失效，被撤 edit 授权经 `derived_from` 级联清除的节点级 Read/Edit 也消失，重开不复活，本进程 pending 撤销同样阻止覆盖。缺失节点与存在但无权节点对非宿主统一 `Denied`/`false`（`may_read` 返回 `Ok(false)`），不通过错误类型暴露存在性；宿主接口保持原契约。
8. **`sql_query` 的绑定值**只接受字符串、数字、布尔（按文本绑定传给 `Archive::select_as`）；`null`/对象/数组返回 `Rejected`。`select_as` 的绑定本身是 `&[&str]`。
9. **事件范围**：`ArchiveHost` 只在成功编辑时记录 `ArchiveEvent::Edited`；异步提交事件未单列（提交失败通过 `commit` 返回值与 `await_writes` 报告）。
10. **`Harness` 同步仍是宿主责任**：`attach_harness`/`open_connection` 只负责“同一库”；`set_clearance` 不会自动广播，宿主必须通过统一 setter 同时更新 `ArchiveHost` 与 `Harness`。`Harness::set_archive` 在宿主里是独占挂载；如果 `Harness` 内部要锁归档，注意不要与 `ArchiveHost` 的 `archive` 连接同时持有两次写事务（它们是不同连接，SQLite busy_timeout 5s）。
11. **`sql:` 块配置尚未存在**：`host/config.rs` 当前拒绝 `sql:`，`HostConfig`/`HostDeps` 没有 Program 定义字段；§9.2 是宿主负责人必须先做的清单项，本任务未改。

## 11. 宿主级验收测试清单（接线后必须补）

本任务的测试证明模块与 `Kernel` 的在途 Turn/提交序列（模拟 `intents.rs` + `llm.rs` 的顺序）；`host/**` 接线后还要在宿主级补：

1. **Edit 同轮生效（follow=true）**：模型一轮里发 `Edit{Keep(1), Edit(1,"rewritten")}` 后正常结束；断言本轮 `branch` 的 `parent` 是编辑节点 E（`Archive::node(commit).parent == Some(E)`），归档头是提交点 C，下一轮模型请求的 input 含 `rewritten` 与本轮输出（`ArchiveHost::turn_prefix(next)` 指向 C）。对应模块测试 `an_edit_rebases_the_in_flight_round_and_follow_true_advances_to_it`。
2. **follow=false**：下一轮前缀是 E（不包含本轮增量）、归档头是 C；若宿主用 `RoundRef::mapped`，断言已 `set_head(E)` 或显式传节点。对应 `follow_false_keeps_the_edit_as_fork_base_while_the_head_is_the_last_commit`。
3. **`tg new` / 节点锚点**：`attach_harness` 后模型（或 `Harness::tg`）用 `new C<E>`、`new self` 等走 `check_inherited` 的命令成功；未挂归档时（对照）为 `Denied`。clearance 同步：`label(root, clearance=5)` 后统一 `set_clearance(h,5)` 两边都放行。对应模块测试 `harness_shares_the_same_archive_including_in_memory`。
4. **`sql:` 块**：配置定义 `sql_programs.programs.all` 后 `input.blocks[].source="sql:all"` 能通过 `HostConfig::resolve`，真实组装的提示里出现 `[sql] rows: …` / `[sql] empty` / `[sql] not-wired: …` / `[sql] failed: …` 的可区分文本；未定义 Program 或名字非法在配置校验即报错（或按备选方案在运行时 NotWired）。对应模块测试 `the_six_outcome_classes_are_distinguishable`、`a_round_reads_what_was_just_committed`、`an_unpersisted_commit_is_not_shown_and_waits_are_bounded`。
5. **预算硬前置**：`item_of` 补字符串 `content` 后，真实 `assemble` 对 4000 字符 Edit 替换返回 `OverBudget`（`over_tokens > 0`），不是静默截断或 `fits`；对应 `the_budget_assertion_pins_the_required_string_content_item_rule`、`edits_change_the_prefix_length_and_over_budget_is_reported_not_truncated`。

## 12. 复现

在 `kernel` 下：

```powershell
$env:CARGO_INCREMENTAL='0'
cargo check --offline --all-features --all-targets
cargo test --offline --all-features --test archive_host
cargo test --offline --all-features
cargo clippy --offline --all-features --all-targets
```

`kernel/tests/archive_host.rs` 共 20 个用例。

- 原 12：六类结果、Keep/Delete/Edit 不可变新节点与旧前缀不变、未授权世界不变、跨分支 write、读己之写/未追平/有界等待、`sql_query` 身份与 ACL、预算、内存归档；
- 新增 7：`an_edit_rebases_the_in_flight_round_and_follow_true_advances_to_it`、`follow_false_keeps_the_edit_as_fork_base_while_the_head_is_the_last_commit`、`a_turn_without_a_recipe_cannot_be_rebased`、`harness_shares_the_same_archive_including_in_memory`、`sql_text_classifies_into_the_error_taxonomy`、`model_sql_rendering_matches_block_rendering_under_truncation_and_hidden_tables`、`the_budget_assertion_pins_the_required_string_content_item_rule`。
- `another_writer_on_the_same_archive_cannot_confirm_a_pending_host_commit` 在同一份归档上启动两个写入器。宿主队列暂停时，另一队列的确认不会推进宿主进度。此时查询返回 `not yet visible`，待宿主写入成功后才返回新行。

## 13. W6-r2 纠偏：临时磁盘契约、水位、动态 tg ACL、SQL 唤醒与授权压缩

本节记录归档读写和恢复的验证边界。

### 13.1 归档模式契约（`HostConfig.archive.mode`）

| 配置 | 实际行为 |
|---|---|
| `archive.path = null`，`mode` 未写 | **`ephemeral`（默认）**：每个 Host 一个私有 SQLite 文件 `%TEMP%/hyperreact-archive-host-<pid>-<n>-<nonce>.sqlite`（Windows 的 `std::env::temp_dir()`；其它平台对应临时目录），真实 WAL、`synchronous=OFF`。**会写盘，不是纯内存**；正常 Drop/`close` 删除 db 与 `-wal`/`-shm`/`-journal`。 |
| `mode = "ephemeral"`，无 path | 同上（显式拼写）。 |
| `mode = "memory"`（任意 path） | **配置校验明确拒绝**：`archive.mode: \`memory\` is not available to the resident host: ... SQLITE_LOCKED ... use ephemeral ... or archive.path ...`。`Host::try_new` 也以 `archive.mode` 错误拒绝，不会静默改用别的后端。原因：常驻 Host 的异步 writer 用第二条 SQLite 连接，shared-cache 内存库没有 WAL，读写并发返回 `SQLITE_LOCKED`（W6-r4 的 P0 根因）。当前产品不提供“真正的纯内存常驻宿主”；需要零落盘的调用方不能使用此宿主归档（无等价 `memory-local` 实现）。 |
| `mode = "durable"`，`archive.path` 非空 | 打开/创建该文件，使用 `Archive::open`（原有 durability），drop **不删除**。 |
| `mode = "ephemeral"` + path，或 `mode = "durable"` 无 path | 配置错误（`archive.mode` 下分别提示不能组合 / 需要 archive.path）。 |

API：`ArchiveHost::ephemeral()` 是规范名；`ArchiveHost::in_memory()` 保留为旧名别名（它自 W6-r4 起一直是临时文件）。`ArchiveHost::open(path)` 仍是持久文件。`Archive::open_temporary` 仅供宿主私有临时路径（`synchronous=OFF`），不可用于 `archive.path`。

**崩溃残留与启动清扫**：强杀/崩溃进程不会运行清理 guard，`%TEMP%` 的该 pid 文件及侧车会残留（进程级夹具实证）。每次创建 `ephemeral` 前执行 `sweep_stale_ephemeral_archives()`：只删除文件名严格匹配 `hyperreact-archive-host-<数字pid>-<数字n>-<数字nonce>.sqlite` 及其 `-wal/-shm/-journal`、且该 pid 已不存在的文件。活进程（包括本进程）的文件、同目录无关文件、带前缀但 pid 非法的名字都不动；平台不能确认 pid 存活时保守跳过。`temp` 目录读不到不另报错，创建新文件时会给出真实错误。未做：跨机共享 TEMP 的 pid 命名空间/回收 pid 碰撞的更强所有权（非本机脚本范围）；按年龄清理。

**磁盘满/写失败**：真实磁盘写满的物理测试未做。以 SQLite `PRAGMA max_page_count` 页数上限（`ArchiveHost::ephemeral_limited(pages)` 文档隐藏测试入口）使 writer 批次返回 `SQLITE_FULL`：`writer_failed()==true`，`writer_failure()` 保留 “database or disk is full” 文本，`commit_ready()` 明确拒绝新提交，`await_writes` 假，`sql_query` 返回显式 `Failed("not yet visible")` 且记未达水位记录；`recover_writer()` 在新连接上重入队未打戳点并成功（`writer_restarts>=1`，两点均可查）。区分为“writer 失败显式上报并重启恢复”，不外推为所有 ENOSPC 场景。只读/不可创建 TEMP 的失败通过创建错误显式返回；未做 ACL 只读目录夹具。

### 13.2 读己之写水位（`QueryWatermark`）

模型轮次因 SQL 输入而推迟组装时，查询从首次检查可见性开始。记下当时的写入器实例、已入队票数和 SQL 进度。只等到这批写入提交，后来排队的写入不能无限推迟本轮。执行时再核对当前访问权限，查询允许看到已提交的新数据，不提供固定时刻的快照。新发起的工具查询按自己的起点取水位。写入器恢复后，轮次改用重放队列的票号，原超时期限不变。压缩引起的重新组装另取水位。

回归用例位于 `w6_context` 的 `deferred_context_*`。分别在第二批写入仍被锁住时验证旧轮可读、新查询继续等待，以及在写入器重启后验证新旧票号不会混用。

变化订阅也按轮询开始时的水位等待。前一批已经提交、后一批仍在写时，只有同一代且配置未变的订阅可以完成上次轮询。宿主重新核对授权和实际查询结果，等待期间只保留写入水位和订阅配置弱引用。新订阅和热编辑后的订阅从新的水位开始。变化信号唤醒的模型轮次若包含 SQL 输入，仍要满足它自己开始读取时的水位。多次提交之间未轮询到的中间结果仍可能合并。

- `Writer::watermark() -> (queued, done)`：`queued` 是曾成功入队的 commit 票数，`done` 是已提交票数；`visible()` 是最高可见节点号。`Writer::failure()` 给最后失败原因。
- 每次 `ArchiveHost::query`（`sql:` 上下文块，kind=`"context"`）与 `ArchiveHost::sql_query`（模型 `sql` 工具，kind=`"tool"`）都追加 `QueryWatermark { kind, state, required, visible_tickets, covered, pending, visible_version, waited_us }`，最多保留最近 256 条：`query_watermarks()` 读取，`clear_query_watermarks()` 清空。**边界**：正式宿主的 `sql` 工具入口（`host/intents.rs::archive_sql`）在 `writes_ready()` 为假时直接返回 `NotYetVisible` 工具结果而不调用 `ArchiveHost::sql_query`，因此这种被延迟的待定读不会产生 `QueryWatermark` 记录；模型仍收到明确的待定态（`w6_context::the_model_sql_tool_says_not_yet_visible_while_a_commit_is_pending_and_never_serves_the_old_view` 验证）。只有真正进入 `sql_query` 的读才落水位。
- `required` = 查询开始时的 `queued` 票数 **v**；`visible_tickets` = 结果确定时的 `done`；`visible_version` = 当时最高可见节点号；`pending/covered` 是 `SqlSource` 的记账（`SqlSource::progress(writer)`）。**成功记录（state=`Rows`/`Empty`）必须满足 `visible_tickets >= required` 且 `covered >= pending`**（`QueryWatermark::reached()`；调试断言）。`state` 取精确值 `Rows/Empty/NotYetVisible/NotAuthorized/NotWired/QueryFailed/Rejected/NoArchive`。
- `sql_query` 在 `caught_up(writer)==false` 时不再读旧快照，返回 `Ok(SqlText::Failed("not yet visible"))`（`Error::from_sql_text` 为 `None` 的可重试态；宿主 `sql` 工具映射为 `state:"NotYetVisible"`），并记一条未达水位记录。上下文块走既有 `text_for_now/text_for_fresh`：预算 0 只返回 not yet visible，预算 >0 才等待至多 budget，超时仍失败，绝不以旧值成功。宿主的 SQL 轮在 `llm::start` 仍先 `writes_ready()` 延迟，所以调度线程不阻塞、`barriers_started==0`。
- 未被延迟的普通轮/另一个无关 Trigger 不等待 writer；`successful_queries_record...` 在慢写期间验证普通 Trigger 已发出请求，SQL 轮等 writer 后一次成功。既有 W6.5 慢写/失败/恢复/编辑等待测试保持通过。

### 13.3 归档读权限的来源和撤销

- `Host::allow_root` 显式配置的整支 `read`、`get` 及其管理级根授权沿用原来的镜像规则。由模型发出的 `tg grant` 仅在授权为整支 `read` 且为 `use` 时产生归档读。模型只获委托管理权或字段读权时，不能藉此读出整支内容，也不能在原有使用权撤销后继续读取。
- `ArchiveAclSource::Read` 记录实际的 `GrantId`。每次在正式调度入口、执行模型意图后、SQL 变化轮询前同步，先查旧授权是否仍有效，再处理新授权。静默级联即使没有事件也会被发现。原授权失效后，同名的新授权不会替它续命。自有分支的 Read 和 Edit 单独管理。
- 同一个 SQLite 授权行可能对应多个来源。只有最后一个引用失效时才删除该行，并更新 SQL 信号的 `acl_epoch`、重置订阅基线及清除相关缓存。读者的其他分支和其他读者的授权独立。已经发给模型的内容无法撤回。
- 撤权使用解耦的两层持久意图。**第一层（不依赖主库写锁）**：`Archive::revoke_grant_with_intent` 在尝试主库事务之前，把 root 及其完整 `derived_from` 删除闭包的指纹（grant id + holder/verb/scope/node/fields + `root` 标记）合并进数据库旁的侧车日志 `<archive.path>.revocations`，用「同目录唯一临时文件 → `write_all` → `sync_all` → 原子 rename → 目录 fsync（尽力）」落盘；主库被另一连接 `BEGIN IMMEDIATE` 锁住超过 `busy_timeout` 5s 时该侧车已经持久。日志带版本、schema `archive_key` 与最多 4096 条 / 4MiB 上限；archive key 不同的旧侧车（数据库被删除重建或复用路径）被忽略，不会污染新库。读侧在读取/解析/比较 archive_key **之前**先查原始文件 `metadata.len() ≤ 4MiB`，并以 `take(4MiB+1)` 封顶实际读取，再保留 `entries ≤ 4096` 校验：原始字节超限（即使 `entries=[]` 且合法 JSON 仅空白填充到 4MiB+1，或 archive_key 属异库）→ `Error::Limit`，`ArchiveHost::open` 拒绝启动、裸 `authorized`/`select_as` 返回 Err；**上限内**的异库 key 文件仍被忽略且不封本地 live grant。
- **第二层（主库可用时）**：`grant_revocations`（`grant_id` PRIMARY KEY + holder/verb/scope/node/fields 指纹 + `at` + `root`）在同一 `BEGIN IMMEDIATE` 事务里写入闭包全部行（root `root=1`，派生行 `root=0`）并执行递归 DELETE。DELETE 成功时同事务清 `grant_revocations` 并随后清除侧车条目、解除内存阻断；DELETE 失败（`BEFORE DELETE` `RAISE(ABORT)`）只回滚该语句并提交主库意图，同时侧车已经是后备；主库事务无法开始（busy/locked）或提交失败时主库表可能为 0，但侧车意图已在。`RAISE(IGNORE)` 让 DELETE 删除 0 行也按失败处理（返回 `Unavailable` 并保留意图），不把仍在的行当成功。
- 只有侧车写入失败（真实文件系统错误，如日志路径不可写）且主库事务也失败/无法开始时，调用才返回 `Err`：不假报成功，当前进程仍保留内存阻断。若侧车失败但主库 DELETE 已真正成功，则撤权确实完成并返回成功（侧车里的陈旧条目因指纹不匹配被忽略）。`Host::try_new`/`ArchiveHost::open` 在侧车日志损坏或不可读时 fail-closed（拒绝启动而不是猜一个可读视图）。
- **R1b 双存储故障边界（未闭，不承诺跨崩溃）**：如果侧车写入本身因真实文件系统错误失败，**并且**主库事务也无法开始或提交（例如另一连接持 `BEGIN IMMEDIATE` 超过 `busy_timeout`、或磁盘满使主库也不能写入 intent），那么没有任何持久存储接受撤销意图。此时 `revoke_grant_with_intent` 返回 `Err`、不假报成功，仅当前进程内存按 id 阻断；一旦修复这两个障碍且未在同一进程重试就重启，新进程没有持久 intent 可加载，旧 grants 行仍可能授权旧读（R1b）。不能承诺跨崩溃持久；若未来可写出独立可靠路径（另一持久设备或只读 fail-stop 标记等）另议。
- 公开撤权入口统一走上述持久路径：`Archive::revoke_grant`、`ArchiveHost::revoke_grant_id` / `revoke_grant_ids` / `revoke_reads_for` 都调用 `revoke_grant_with_intent`（不再有普通 DELETE 旁路）；批量 helper 只把实际删除的 root 行计入返回值，失败的行保留意图/阻断且不计数。这些 helper 只操作归档 ACL 存储（不替代正式 Host 的 `withdraw_root`/`tg revoke` 对 Harness 与 `archive_acl` 来源账目的同步）；嵌入方直接调用它们不会自动改写 Harness 权限，但被拒的归档读仍按持久意图 fail-closed。
- 失败后同一宿主按 grant id 关闭访问并保留 `PendingRevoke` 账目，`reconcile_archive_reads` 在每次同步中重试；恢复成功才删除行、清理意图并解除阻断。阻断只针对被撤 grant id：同一 holder 的其他未撤来源（自有分支 Read/Edit、其他目标/分支的 root Read）以及未撤读者仍可读。
- 崩溃/重启恢复：`ArchiveHost::open`/`ephemeral`/`ephemeral_limited` 在交出连接前调用 `Archive::adopt_pending_revocation_blocks`，同时读取主库 `grant_revocations` 与侧车日志，把仍匹配活行指纹的 root 与派生 id 加载为共享的 fail-closed 集合（`Host::try_new` 随后从两处 root 取并集恢复 `PendingRevoke` 并立即重试；主库仍锁或 DELETE 受阻时保留侧车/主库意图，主库可用后重试删除整闭包并清空两处意图）。`cover`/`find_at`/`find_write` 与 `select_as` 的 `grants` 视图都排除待撤 id；行被真正回收后两处意图清除、阻断解除。旧行仍存在时重新授予不会复用/复活它：`Archive::grant` 对待撤行（主库或侧车）不做去重，分配新的 grant id，旧行继续被排除。
- 临时归档（ephemeral）的 `TempArchiveFiles` 清理和启动清扫同时删除 `.revocations` 侧车；文件命名规则把该后缀识别为同属一个临时库。
- 裸 `history::Archive::open` 不加载内存 `pending_reads`，但 `cover`/`select_as`/`authorized` 直接读取 `grant_revocations` 与侧车日志并按活行指纹排除待撤行；`may_read` 保留为纯 ACL 行谓词（task-10 已把它在强制删除失败后为 true 作为“行仍留在 SQLite”的证据断言），宿主挂载的连接（含 `open_connection` 共享与 Harness 挂载）在打开时已加载 id 阻断，读路径 fail-closed。
- 回归：`kernel/tests/w6_context.rs` 的 `failed_revoke_restart_fails_closed_preserves_other_readers_and_reclaims`、`failed_dynamic_revoke_blocks_only_its_grant_and_regrant_never_revives_it`、`failed_revoke_abrupt_crash_does_not_resurrect_and_restart_reclaims`（子测试 `failed_revoke_abrupt_crash_child`），以及 r2 新增的 `busy_write_lock_revoke_sidecar_survives_restart_and_reclaims`、`busy_write_lock_sidecar_fails_closed_while_obstructed_then_reclaims`、`public_archivehost_revoke_helpers_use_durable_intent`；`kernel/tests/context_acl.rs` 的 `public_revoke_grant_is_durable_and_blocks_derived_read_children_until_reclaim`、`revocation_journal_write_failure_never_reports_success_and_stays_fail_closed`，以及 hardening 新增 `oversized_journal_is_rejected_before_read_and_foreign_key_design_is_enforced`、`journal_raw_byte_cap_accepts_exactly_four_mib_and_rejects_one_more_byte`、`double_storage_failure_only_blocks_in_memory_documented_boundary`。独立复核原 12 探针全绿，E1/E2/E4 绿，原 E3（把无持久 intent 的复活当特征化）在 r2 修复后按新契约翻转为拒绝 alpha。
- 未闭：R1b 双存储故障边界（见上，侧车写失败且主库事务无法开始/提交时无持久 intent，仅内存阻断，不承诺跨崩溃）；真实物理断电/WAL fsync、侧车写入中途 ENOSPC 的逐字节断电测试、多进程同时写同一 durable 文件及其侧车未实测；跨进程并发写侧车是最后写入快照覆盖（进程内由互斥锁串行），当前保证范围是单 Host 进程 owner；裸 `Archive::may_read` 边界照旧；若主库连只读快照也不可得（例如 EXCLUSIVE 锁或库损坏），无法取得活行指纹写侧车，只返回错误并保留当前进程内存阻断，不在本保证内。
- 回归覆盖原 W6-r5b 反例、撤销使用权与撤销委托管理权之间的 SQL 结果、独立宿主根授权、无通知级联、字段读、变化信号和强制 SQLite 删除失败。

### 13.4 SQL 变化信号的 writer 完成唤醒

- `history::Writer` 新增 `WriterNotifier = Arc<dyn Fn() + Send + Sync>`：`Writer::start_with_notifier`/`set_notifier`，writer 线程在每批 `save_batch` 成功并更新 progress/notify_all **之后**（不持 progress 锁）调用通知；线程退出（失败或队列关闭）也调用。`ArchiveHost::set_wake_notifier` 安装/清除并把同一 notifier 带入 `recover_writer` 的新 writer。`Host::try_new` 在构造后把 `StopHandle::wake` 作为 notifier 安装；`next_wake_us` 对健康 writer 不再提供 1 ms 轮询。
- 效果：空转的 `run_loop`/`run` 在 writer 提交后立刻被 `StopHandle` 的 generation 变化唤醒 → step → `poll_sql_changes` 看到 `writes_ready()` → 发信号；`hr-host` 的 1 s `IDLE_RECHECK` 与测试里更长的兜底不参与。失败 writer 退出时也唤醒，`maintain_archive` 仍按 100 ms 间隔恢复。
- **必跑确定性测试（r2b 重写）**：`w6_context::an_idle_formal_host_is_woken_by_the_writer_to_emit_sql_change_signals` 不再依赖“环后采样 armed>=rounds”或任何墙钟阈值。驱动线程在每轮前先对宿主自己的归档文件取 SQLite WAL 写锁（`BEGIN IMMEDIATE`），因此 writer 在宿主到达信号等待前不可能完成 T1 提交；驱动线程等到宿主循环真正进入“空闲、无近期限、有已提交未发信号”的 `StopHandle::wait`（遥测 `signal_idle_waits` 递增且 `in_signal_idle_wait` 为真、commits==index+1），随后释放写锁。测试断言：16/16 信号送达且值为当轮 `value-i`、`signal_idle_waits==16`、`writer_wakes_observed==16`（每次等待返回时 StopHandle generation 改变 **且** `ArchiveHost::writer_watermark().1`（done 票数）推进，即真实 writer 完成通知唤醒，而非旧 3 s 兜底或远未来 expiry）。不再有 `idle_fallback_fired` 断言（该夹具的 timeout 是 ~11.5 天远未来 expiry，断定性地无法由它结束）。独立重跑 10/10 全部通过（每次 16/16），两次连续全量 `w6_context` 均 **34 passed / 0 failed / 1 ignored**（`r2b/idle_rerun_1..10.log`、`r2b/w6_context_full_1/2_r2b.log`）。
- **墙钟延迟移入 opt-in**：`#[ignore]` 的 `idle_writer_wake_latency_opt_in` 用同一夹具记录“循环观察到 T1 RoundCommitted → 消费者请求到达传输”的延迟并打印分布，不设通过/失败阈值（含驱动线程 1 ms 轮询发现 `in_signal_idle_wait` 后释放锁的时间）。一次单次非受控记录：min 7.870 / P50 19.919 / P99 28.872 / max 28.872 ms（`signal_idle_waits=16, writer_wakes_observed=16, max_idle_wait_ms=19.281`，`r2b/idle_optin_perf.log`）。这是调试夹具量级参考，不是 hr-host 子进程/真实模型的端到端尾延迟，也不是受控性能结论。

### 13.5 W6.7 预算触发压缩 → 授权 → 新节点（同一轮，无额外模型调用）

- `host::assembly::AssemblyError` 新增 `CompactionRequired { plan: budget::CompactionPlan }`：仅在 `degrade_suffix` 后仍不满足窗口、且 `budget::plan_compaction` 给出 `plan.fits() && !steps.is_empty()` 时返回；否则仍是既有 `OverBudget`（计划不可行、或策略全部禁用等）。计划本身仍由既有 planner 产生（四步有序、仅 Keep/Delete/Edit、成对工具调用/结果整组处理、不拆受保护 system/developer）。
- Host 新增 `compaction_plan(trigger) -> Option<&CompactionPlan>`（最近一次计划）、`authorize_compaction(trigger)`、`withdraw_compaction_authorization(trigger)`、`compaction_authorized(trigger)`；每次报告还向总线发 `EventKind::Other("compaction.planned")`，data 含 `trigger,before_tokens,after_tokens,limit,steps,step_kinds,authorization_required,plan`。
- 未授权：不执行计划、不发超限请求，该轮 `fail_round` 的 `RoundAborted` 原因含 `OverBudget` 与 `history compaction needs an authorization ... call Host::authorize_compaction`；已映射 head/旧节点不变。已授权：`llm::start` 在同一轮内按 step 顺序调用 `ArchiveHost::edit`（`RoundRef::trigger(source, ring, node=当前 turn 前缀的已存节点)`，走归档 ACL：非宿主需自有分支 Edit；`history::edit_as` 逐次原子、若会拆散工具对返回 `Rejected/unpaired` 且不发布；`into=None` 时新节点登记在源分支/由 `edited_into` 记录）；每步成功后 `ArchiveHost::rebase_turn` 改写本轮在途 `Turn.recipe.point` 并用 `Kernel::retarget_prompt_from` 改 slot，随后以 depth=1 重试同一轮装配一次。只成功装配并发送**一个**模型请求（`transport.requests` 只增 1），不额外调用模型。第二轮仍 `CompactionRequired` 则显式 abort，不递归。
- 测试 `a_budget_triggered_compaction_plan_runs_after_authorization_into_new_nodes_without_an_extra_model_call`（`budget.model` 上下文 220、输出上限 24；真实 `sql` 工具调用+结果对加 900 字助手项）：前两轮各发 1 请求；第三轮未授权 → 请求数不变、1 条 `RoundAborted`（reason 含 OverBudget/authorization）、`compaction_plan` 可行且 `before_tokens>limit>=after_tokens`、1 条 `compaction.planned`、原 head 不变；授权后第三轮 → 总请求恰 +1，旧 head 不可变可重载，`archive.chain(new_head)` 含以旧 head 为 `edited_from` 的编辑节点且最终 commit 的 parent 是最后编辑节点，历史项数减少，`s1` 的 function_call 与 function_call_output 计数相等（整对保留或整对移除，不拆半），下一轮请求包含 `compacted-ok` 且不再包含被压掉的 900 字 B 项，Trigger 仍持有新分支的 Edit 授权。
- 边界：授权只有 `Host::authorize_compaction` 这一受信宿主 API（尚无 CLI/config/tg 授权入口或审批 UX）；未做真实复杂图像/多段 schema；只验证单 Trigger、函数协议、`core=false+tail=["sql"]`；“新分支”是新增不可变编辑节点并 remap head（`edited_from/edited_into` 语义沿用 `history.rs`），不是新启动独立 Trigger；并发在途轮/同时编辑没有专门回归；按提案逐 step 顺序调用 edit 意味着多 step 时会产生多个中间编辑节点（每个都保留），最终 head 是本轮 commit 在最后编辑节点上的普通子节点。

### 13.6 小规模同负载数值与未测清单

- 归档微基准 `examples/w6_r2_bench.rs`（同一 60 次 2 项载荷点、200 次 `SELECT count(*) FROM checkpoints` 查询、单进程、未交错、debug 构建、非受控机器）：`ephemeral`：`commit` 入队 P50 8.2 µs / P99 23.3 µs，提交到 `await_writes` 可见 P50 1457.7 µs / P99 8364.7 µs，查询 P50 2340.0 µs / P99 4533.9 µs，打开期间 db 4096 B + wal 2,245,432 B + shm 32,768 B = 2,282,296 B。`durable` 同负载：入队 P50 9.7 / P99 29.9 µs，可见 P50 3843.9 / P99 15346.1 µs，查询 P50 2253.3 / P99 3598.0 µs，磁盘字节相同（WAL 未 checkpoint）。原始输出 `archive_microbench.log`。仅作量级参考：一次运行、不同时不同机器负载，不能当作 ephemeral/durable 的统计显著结论。

- **未测/未做**：真实物理磁盘满与只读 TEMP；旧版 shared-cache 与新版 temp-WAL 的同负载交错对比；hr-host 进程或真实模型中 SQL 信号空闲尾延迟；大量并发/长稳 40 轮以上的额外压力（本轮回归保留既有 40 轮）；跨机 TEMP/回收 pid；W6.7 的 CLI/审批链、多图压缩、并发编辑竞争；动态 tg 授予/撤销归档 Edit（契约无 edit 动词）；同 holder/target/right/level 的双动态来源（权限库拒绝重复授权）；在途 SQL 信号 payload 撤销清洗窗口的真实端到端反例（防御性分支）。

## 14. W6 seal（full-context-archive）：有界内存、满队列拒写、只读与多步压缩实效

本节记录在当前基线（1db8db5）上补做并验证的边界，以及仍然未闭的风险；不改变前文契约，只把此前未受控的边界明确化。

### 14.1 有界内存：编辑事件日志与恢复用 pending 列表

- `ArchiveHost.events` 由无界 `Vec` 改为有界 `EventLog`：容量 `archive_host::EVENT_LOG_CAPACITY = 256`，挤出最旧事件时 `dropped` 累计自增，`dropped_events()` 可读且不因 `drain_events()` 清零。旧实现对每次成功编辑（Keep/Delete/Edit、授权压缩的每个 step）都追加事件，而正式宿主从不调用 `drain_events()`：长驻进程会随编辑轮数无界增长；现在严格有界且丢失可观测。
- 恢复列表 `ArchiveHost.pending` 只在 `commit()` 中保留尚未打戳（`stored_id` 为 None）的点：每次 `commit()` 先剔除已打戳点再追加新点；`await_writes` 成功 barrier 后也调用 `prune_pending()`（旧实现只在 `writes_ready()` 里剪，直接 `commit`+`await_writes` 的调用方会累积已提交点）。`history::WRITER_BATCH = 32` 公开为常量（`history.rs` 线程实际用它切批）：已接收但尚未打戳的点至多 `WRITE_QUEUE(256) + WRITER_BATCH(32) = 288`，`commit` 内有 `debug_assert!` 固定这一上界。`pending_points()` 的文档随之改为“已打戳点由下一次 `commit`、成功 `await_writes` 或 `writes_ready` 剪除”。
- 相关测试：`kernel/tests/w6_archive_seal.rs::undrained_archive_events_are_bounded_and_loss_is_reported`（270 次编辑后保留 256 条、`dropped_events()==14`、加载全部节点仍成功）；`kernel/tests/w6_archive_seal.rs::pending_recovery_list_stays_bounded_for_undrained_commits_and_is_pruned_by_await`（不调用 `await_writes`/`writes_ready` 的提交火线）：队列满时公开 `commit` 明确返回 `Rejected("archive writer queue is full")`，`pending_points()` 始终 ≤288；等待 writer 打戳后再 `commit` 一次即掉到 1，成功 `await_writes` 后为 0。
- 未改动的边界：`query_watermarks` 原本即有 256 条上限；`heads`/`head_versions`/`archive_grants` 按 Handle 记账，随注册过的代际增长（不在历史/事件内存范围，本轮未动）；`pending` 的“至多 288”依赖唯一的 `Writer` 批大小 32 与同步通道容量 256，不适用于未来新增第二个 writer 的实现。

### 14.2 W6.5：满队列在正式宿主 commit 预检被拒、只读文件显式拒绝、`sql` 工具慢写显式待定

- **满队列（Round91 Phase18 backpressure，取代旧 abort 行为）**：低层 `ArchiveHost::commit` 仍明确 `Rejected("archive writer queue is full")`（`w6_archive_seal` 的满队列火线测试不变）。正式 Host 的模型轮到 commit 点后，在 stale-edit/head CAS 检查之后、任何破坏性步骤（`pair_searches`、`turn.take`、suffix/output take、materialize、`commit_branch`）之前调用 `ArchiveHost::commit_backpressure()`；alive-but-full writer 只置 `ModelRound.archive_backpressure=true`，round 保持 `Committing`，turn/suffix/output 原样保留，不 emit `RoundCommitted`/`RoundAborted`、不改映射 head、不 enqueue 点。`ModelRound::can_advance` 对该 flag 返回 false，所以 `next_wake_us` 不会提供 `now+1` busy-spin；既有 writer completion notifier（`StopHandle::wake`）在每批提交后唤醒 host，下一次 step 重试；有 room 时清 flag 并只 commit 一次。writer failed/stopped 仍由 `commit_ready()` 产生显式 `archive commit failed` abort（既有 `writer_failure`/recovery 测试保持）。测试：`w6_context::the_formal_host_defers_a_commit_while_the_archive_queue_is_full_then_commits_exactly_once`（full 期间 requests=1、零 committed/aborted、head/pending 不变、blocked flag、不请求 now+1；释放锁后恰一次 committed、SQLite行恰一份、后续 delivery 正常）；`cancelling_a_backpressured_round_does_not_commit_or_wait_for_the_writer`；`estop_during_archive_backpressure_aborts_safely_without_commit`；`a_stale_edit_wins_over_a_backpressured_round_before_it_can_commit`（edit barrier 在满队列等待中仍使旧轮 stale abort，永不覆盖新 head）。
- **只读归档**：`archive_host::ArchiveHost::open` 对带只读属性的已存在持久归档返回明确错误 `query failed: attempt to write a readonly database`（`w6_archive_seal::a_read_only_archive_file_is_refused_explicitly_instead_of_running_degraded`）；正式入口 `w6_context::try_new_refuses_a_read_only_archive_file_instead_of_running_without_persistence` 断言 `Host::try_new` 返回含 `archive.path`/`cannot be opened` 的错误，不会以 unwired/仅内存降级运行。仍**未测**：目录 ACL 只读、TEMP 不可写（需 ACL 夹具）、运行中途物理盘满（仍用既有 `ephemeral_limited(pages)` 页上限模拟 SQLITE_FULL）。
- **`sql` 工具的读己之写**：`w6_context::the_model_sql_tool_says_not_yet_visible_while_a_commit_is_pending_and_never_serves_the_old_view`。外部锁卡住 writer 时交付普通文本轮提交 alpha（SQL 工具轮不被 `round_reads_sql` 延迟，因为没有 `sql:` 输入块）；下一轮模型发 `sql` 工具调用，正式宿主短路返回 `{"state":"NotYetVisible","text":"[sql] failed: not yet visible"}`——既不是 `Rows` 也不是 `Empty`，随后一轮请求里模型确实看到这个待定态且没有 `[sql] rows:` 旧值。释放 writer、等水位可见后再次发同一查询，工具结果为 `Rows` 且是 `[4]`（根+三次提交），成功 `QueryWatermark` 满足 `visible_tickets>=required && covered>=pending`；历史里早先的 `NotYetVisible` 保留顺序，但最新工具结果在它之后。**边界**：该短路路径不调用 `sql_query`，故没有 `NotYetVisible` 的 tool 水位记录（见 §13.2 更新）。


### 14.4 Round91 Phase18：writer 吞吐测量与零间隔 N1000 背压复验

- **writer 真实吞吐（`ArchiveHost::ephemeral`，sync OFF 的临时库，非 durable 安全结论）**：临时 probe（已移出产品，证据 `PHASE18-ARCHIVE-BACKPRESSURE/instrument/phase18_writer_probe.rs`）在 writer 线程单独持续写时：100B payload 600 commits，total 26.59ms ≈ **22,565 commits/s**（queuefull refusals 20，await drain12.56ms）；4,800,000B payload 80 commits（未填满256队列）drain **239.57ms ≈ 333.8 commits/s（约3.0ms/commit）**。实现仍是 WAL + 最多32点/事务 + 每批 `tx.commit()`；ephemeral 建库 `PRAGMA synchronous=OFF`（临时文件随 owner 清理，不是 durable），持久库沿用普通同步耐久，未降低任何同步设置，也未改 `WRITE_QUEUE=256` / `WRITER_BATCH=32` / pending上界288。
- **临时合并 Phase17 cache（仅 evaluator；Phase17分支保留不动，不进入archive fix提交）**：`awake-n1000-abba-r1..r3`，A1→B1→B2→A2，8img、N1000、零间隔、原始raw全保留不筛行；12 runs 共 **12,000/12,000 committed，0 aborted/error**。Phase17单独时candidate373/2000aborted已消失；所有candidate轮均 `RoundCommitted` 且 SQLite只存一份。均值/尾部见 `REPORT.md`；候选mean约470–540µs（baseline约1379–1971µs），但出现约87–101ms单次writer排空等待max（p50约336–392µs、p99约1049–1161µs）：**均值大降但罕见tail显著变差**，需按invariant 5报告而非隐藏；所有等待均非busy-spin。
- **语义边界**：backpressure只for alive writer and queued room accounting `queued-done<capacity`；pending队列内存仍≤288（cache不改变writer队列）；writer失败/停止不当作可重试，仍显式abort并保留既有recover_writer。Host单线程是主要提交者；若外部并发直接调用 `ArchiveHost::commit` 恰在preflight与提交间填满，仍走显式失败（不会静默丢/假成功），该非Host调用模式不在新保证内。
### 14.3 W6.7：真实捕获图像历史的多步授权压缩（替换+删除）及 Edit ACL 复核

- `w6_context::authorized_multi_step_compaction_replaces_history_image_and_deletes_large_output_then_next_round_reads_it`：Reactor 模型 Trigger 配置真实 capture feed（latest），观测默认场景（DPR 1.0）后经 `staged_for_mut` 注入带 annotation 的 `PreparedImage`；上下文上限 1800/输出上限 24。轮 1 正常发送并提交（请求含图片 URL 与 annotation 文本 `critical-ui-note`；历史项为 `input_image` + `input_text` 注解，另有 8000 字符助手输出）。轮 2 装载第二帧后首次未授权：只报告计划、不发超限请求、原 head 不变；计划 `before_tokens=3442, after=127, limit=1800`，步骤恰为 `[DropImages, DeleteItems]`：第一步 `Edit(1, "react\n<annotation文本>\n[images dropped: 1]")` 把混合图像项**替换**为保留下来的文字与可见标记，第二步 `Keep(1), Delete(1)` 删掉超大的助手输出。授权后同一轮只发一个请求（requests 恰 +1，共 2）；`new_head` 的 parent 是最后一步的编辑节点；编辑节点不靠 `parent` 串联而由 `edited_from` 链接：从最后编辑节点回溯得两条（最后=DeleteItems，前一条=DropImages，最老一条的 `edited_from == old_head`）。新历史不含 FIRSTFRAME/长 A，含 `critical-ui-note` 与 `[images dropped: 1]`；旧 head 重载内容逐字节不变；Trigger 仍可对移动后的新分支使用 Edit；下一轮请求读到 `compacted-ok`、保留文字与标记，不再含旧图/长输出。
- `w6_context::an_authorized_compaction_without_the_archive_edit_grant_is_refused_and_sends_no_over_budget_request`：正式 `HostConfig::check` 配置，两轮先用满预算内的小历史；宿主持久 `authorize_compaction(handle)` 批准后，收回该 Trigger 的归档 Edit grant（`grants_of("T1")` 的 Edit 行），再触发超预算轮。`apply_compaction_plan` 第一步 `ArchiveHost::edit` 返回 `not authorized`：`RoundAborted` 原因含 `authorized compaction could not be applied` 与 `not authorized`，请求数仍为 2、没有新 `RoundCommitted`、head 仍是旧 head；计划仍被报告为可行。说明仅靠宿主布尔批准不够，归档 ACL 仍是独立否决点。
- **仍未闭合/需独立复核**：①**PHASE50 已闭合文档缺口——历史关键帧 pinned 身份持久化**：`PreparedImage.pinned` 经 `SuffixPart.pinned` → `CommitSuffix::from_parts`（`CommitEntry::PreparedImage.pinned`）→ `materialize` 写入正式提交历史的 `input_image` part，只有 `pinned:true` 才写 host-only `pinned:true`；`false`/旧历史缺字段保持完全旧的 part 形状且默认未固定。`host/assembly.rs::item_of`（及 `harness.rs::shape_item`、`request_cache::item_parts`）读取该字段设置 `ImageShape.pinned`，因此跨轮 reload/压缩预算的 `Item.pinned`（`item.pinned || images.any(pinned)`）保留，DropImages/DeleteItems/EditSegments 等既有 pinned 保护生效；pinned 项永不进入 DropImages，未固定的其他历史项仍可被 drop（见下）。该标记仅存在于 archive/history CachePoint JSON（一个布尔，不复制 URL/像素/原始额外字节）；`prompt::request_with_renewal` 对 owned provider copy 剥离 host-only `pinned` 字段，live suffix/wire 由 `suffix_item` 构造时不带该字段，provider 输入 schema 不变。`CommitSuffixCache` key 包含 pinned。测试：`kernel/tests/pinned_keyframe.rs`（真实 staged PreparedImage true/false 正式提交→archive item/reload→rewind→durable checkpoint恢复→恢复后新请求；以及 3800-token budget 下 durable checkpoint 恢复并显式 retarget 到归档 prefix 后的真 Host 计划/授权压缩只替换 unpinned 项、保留 pinned 项与身份；旧历史无字段默认 unpinned）与 `host::assembly::tests::phase50_item_of_reads_persisted_pinned_identity_and_old_history_stays_unpinned`。边界：pinned 是宿主提供的元数据，不推断真实世界“关键”性；只保护压缩/截断选择，不阻止宿主显式 edit/delete/revoke；view 观测图像仍 ephemeral 不入历史；无新增 CLI/config 生成 pinned 的 UX（仍由可信嵌入/staged 提供）。②多步计划不是整计划事务：每步 `edit_as` 原子，若后续步失败，前面已发布编辑节点不回滚（本轮两条路径均成功或第一步被拒，未构造中途失败；需要产品决定是否整计划回滚）。③压缩授权仍只有受信 `Host::authorize_compaction` 布尔 API（无 CLI/config/tg/审批 UX、无逐计划摘要/时限/不可抵赖审计记录；`compaction.planned` 总线事件仅含计划数据）。④并发在途轮与同时 Edit 竞争未专门回归；单 Trigger 多轮并发提交会被 commit-base CAS 拒绝（本轮实测为 `archive commit conflict` 行为，非本任务变更）。⑤仍未做真实物理磁盘满、只读 TEMP/目录 ACL、跨进程崩溃时 pending 队列恢复（崩溃丢失未落盘提交属于 async 契约边界），以及 hr-host 子进程/真实模型端到端复验。

## 15. P05 / G-14 内容类别、宿主投影与强制读取（在 §1–§14 之上的增量）

> §1–§14 是 T-C1/W6 历史接线说明；其中“未改 host/**”等描述已过时。正式 HostConfig 接线见 `kernel/src/host/{config,mod,llm}.rs`，本节的 Principal/内容类别规则优先于旧文仅按 clearance 的描述。

### 15.1 Principal 与句柄集合

- `ArchiveHost::Identities` 保存 `classes: Mutex<HashMap<Handle, ContentClass>>`；`resolve` 得到的 Principal 带 `allowed_classes`（默认 `NONE`）。`ArchiveHost::set_content_classes(trigger, classes)` 仅由宿主调用，与 `Harness::set_content_classes`、`Host::set_content_classes` 同步。
- `ArchiveHost::principal_for(handle, ring) -> Option<Principal>` / `principal(&round)` 每次按当前映射推导；撤销或重标立即影响后续 SQL/编辑/前缀读取，但不撤回已发送给提供者的请求。
- `ArchiveHost::label_content(&mut self, who, node, add, remove)` 包装 `History::label_content`：仅 `who.is_host()`，非宿主 `Error::NotAuthorized`；`content_label_audit()` 可查写审计。`ArchiveHost::label(handle, creator, clearance)` 是旧的数值标签包装，不能修改内容类别。

### 15.2 读取与编辑走 Principal

- `ArchiveHost::prefix(node)` 仍是**可信宿主原始**前缀；模型可见路径必须用 `prefix_for(&who,node)` 或 `turn_prefix_for(&round,node)`。`prefix_for` 非宿主走 `Archive::load_for`，沿结构 parent 链逐节点检查 clearance+类别位+读授权；编辑/压缩节点的工作来源（`edited_from` 链）类别并集与最大 clearance 已由 `publish` 写入节点自身，避免沿 parent 链检查弱于来源。拒绝或节点缺失统一 `Error::NotAuthorized`，不泄漏存在/字段。
- `ArchiveHost::sql_query(round, …)` 继续先做 `select_as` 身份/类别过滤（受限 SQL 的 `checkpoints.content_classes` 列对授权读者可见，审计表不可见）；`query` 与变化检测 `SqlSource`/`ChangeDetector` 也使用调用者 Principal，撤类别后信号不再包含敏感行。
- `ArchiveHost::edit(round, intent)`：非宿主先按目标源做 `History::may_edit`（编辑授权+完整读结构/编辑来源链（`authorize` 检查）+类别/clearance，以及 into 写权），失败在任何陈旧头/节点 id 诊断之前统一 `NotAuthorized`；授权后再比较 CAS/stale head。编辑通过 `History::publish` 继承 parent/source 链全部类别并集，`clearance` 取最大，洗不掉标签；新前缀通过 `load_for(&who, outcome.node)`。预算压缩（§13.5）走同一条 `edit`，所以同规则。
- `Harness::bind` 使用 `load_for(&principal,node)`；预算 `rewind_gate` 裁剪出的自包含根把来源结构链+`edited_from` 链的类别并集与最大 clearance 附在 CachePoint provenance；首次 `save_batch`（即使 `parent=None` 或位于同批未保存祖先前）把 provenance 与直接已保存 parent 的 metadata 合并，写入 root 及后续提交的 `content_classes`/`clearance`，不靠审计或事后标注。`History::principal` 把 `Harness.classes` 的 `allowed_classes` 并入；`C<id>`/`node:<id>` 锚定在 `prepare/prefix_for` 按类别拒绝；`tg get/set/new` 不接受或暴露宿主字段。模型续轮在 `host/llm.rs::round_prefix_authorized` 按当前 Principal 验证整条 recipe 前缀，失败记 `input assembly failed: history prefix is not authorized for this principal`，不发请求。

### 15.3 宿主低权投影 API

```rust
pub fn ArchiveHost::project(&mut self, source: i64, ops: &[history::Op]) -> Result<i64, Error>
pub fn ArchiveHost::node(&self, id: i64) -> Result<Option<history::NodeInfo>, Error>
pub fn ArchiveHost::chain(&self, id: i64) -> Result<Vec<i64>, Error>
pub fn ArchiveHost::authorized(&self, who: &Principal, verb: Verb) -> Result<Vec<i64>, Error>
pub fn ArchiveHost::grant(&mut self, issuer: &Principal, holder: &str, verb: Verb, scope: history::Scope, node: i64, fields: Option<&[&str]>) -> Result<i64, Error>
```

`project` 只接受宿主调用（`Archive::project_context(&Principal::host(), …)` 非宿主 `Protected`）。它从 source 生成独立节点：`parent=NULL`、`edited_from=source`、`edited_into=source 分支根`、`content_classes=0`、`clearance=0`；system/developer 保护与工具配对校验同普通编辑，替换文本由 `ops` 明确提供。原节点/链字节、标签、head 均不变（除非宿主自己 set_head）。每次成功投影写 `kind='projection'` 审计（before=继承并集、after=0、removed=before、actor=host）；失败不写。

低权使用：宿主 `grant` 低权句柄对投影节点 `read`；该句柄 `prefix_for`/`C<projection>` 可读；对原 `source` 的 `prefix_for`/SQL/锚点均 `NotAuthorized`/`Denied` 或空。投影 `clearance=0` 在套件中验证，可被 clearance 0 的低权模型请求。

### 15.4 未闭

- 节点内 item 级自动混合脱敏：PHASE48 首版新增宿主显式 per-item 类别标签（`label_item`/`item_content_labels`，仅 leaf 视图、节点 union 下界不降）、`item_labeled` 标记与审计、Edit/压缩/续轮继承、host-only `project_visible`（只保留 label⊆allowed 的 item，其余非保护项替换为宿主 marker，新自包含节点 union=保留 label，低权只能读该投影；未标注或无完整行 fail closed）。仍**未做**自动 PII/health 分类、自动混合字符串部分脱敏、逐项 clearance、对所有历史有子节点视图的追溯标注，以及 Host checkpoint/recovery 对该新增 archive 表的打包/恢复；仅供宿主/Ring1 精修层显式调用，不是模型 tg/config 表面。原节点级 union 与 §10/§15 强制读取全部保持不变。
- 旧浏览器桥 `browser.rs` legacy `edit` 只改宿主 `load_for`，无正式 HostConfig 身份/类别配置，整体按可信宿主边界。
- 新模型子实例默认无凭证，不继承宿主集合；宿主须调用 `set_content_classes`/`set_clearance` 显式赋权。锚定成功时子实例获得继承前缀节点的只读节点授权，Host 也对其后续 authored/裁剪前缀节点补只读节点授权（绝不给继承分支 Edit）；标签过滤仍按子实例自身默认 NONE 凭证执行，带标签节点保持隐藏。
- 未新增自动摘要/自动脱敏器；只具备显式编辑/投影与继承。


## Checkpoint boundary (P08)

The context archive is the durable history authority; a schema-v1 checkpoint stores archive evidence (configured path, presence, durable visible version, per-slot head counts), prompt recipe anchor node ids / definition-only fresh prefixes, the archive ACL attribution ledger, and host-only P05 identity credentials. Recovery never rolls the archive back, deletes nodes, rewrites commits, or reissues an old effect ticket. It refuses startup if the archive path/presence/visible-version evidence is mismatched or older.

P08 integration is now wired end to end to the real SQLite ACL. The Host ledger records `OwnBranch` and delegated whole-branch Read sources by exact grant-row fingerprint (fields/issuer/at/derived_from plus branch), reconciles on `sync_archive_acl`/restore/`ensure_archive_grants`, carries legitimate rows across recovery-opened target branches only when the exact live row and full-field `may_read` on the old branch still hold, and revokes rows for live-source withdrawal, expiry, old generations or out-of-service targets. SQLite may reuse a deleted highest grant id: a reused id with a different fingerprint is dead identity and is neither carried nor revoked through the successor. Field-restricted projection rows are never promoted to whole-branch `fields=NULL` Read. Legacy (pre-r8) active ledger entries without fingerprints fail closed: branch-bearing r7/pre-r8 entries are migrated only by matching an unambiguous exact live host whole-branch row (`holder`, `verb`, `scope=branch`, saved branch root, `fields IS NULL`, `issuer=host`, no `derived_from`), after stale-read handling unconditionally withdraws the untrusted legacy Harness source; the matched old SQL row is then revoked through normal reconciliation. A reused id naming a field-restricted successor does not match, so that successor is neither deleted nor used for carry. Branchless pre-r7 active legacy entries are rejected at startup before mutation with a migration error; none are silently dropped while old SQL authority survives. End-to-end tests include `recovery_macro_workflow` (12 tests including r8/r9/r10 carry, legacy and tamper regressions), `recovery_p05_credentials` (P05 credentials/downgrades and own-branch row reuse), `host_recovery`, `recovery_hrhost`, `recovery_process`, `recovery_scripted`, `context_acl` and `content_classes`.

Fingerprint-`Some` mismatches are fail-closed too (r10). Restore considers a delegated Read entry trusted only when `archive_acl_live_row_checkpoint` proves the current SQL row by exact saved id/holder/verb plus saved branch and the full fingerprint (fields/issuer/at/derived_from). A fingerprint-None legacy entry or a Some mismatch/tamper is untrusted: if its Harness source is still live, `stale_reads` immediately withdraws it and never retains it based on current DB `full_read`. Reconciliation may re-adopt only the exact saved grant id that still satisfies the complete host-issued unrestricted whole-branch predicate (`scope=branch`, saved branch node, `fields IS NULL`, `issuer=host`, no `derived_from`); tampering `at`, `fields`, `issuer` or `derived_from` therefore still revokes/removes the old whole SQL row after the source withdrawal. A reused restricted successor does not match: it is not adopted, revoked or deleted, and never preserves/carries authority. If a mismatched entry's id/branch/holder/verb now points at a different unrestricted whole-branch row (ambiguous branch/metadata tamper), restore refuses startup before mutation with an explicit unsafe-restore error. Normal valid r8 fingerprints keep/carry/revoke as before. Boundary: the checkpoint checksum is integrity (not a keyed signature); this fail-closed rule is any mismatch between the recorded ledger identity and the live SQL row, not protection against an attacker who can also rewrite the archive DB itself.

P05 credentials are snapshot state, not TriggerConfig: `HarnessCheckpoint.clearance` and `.classes` and `HostCheckpoint.archive_identities` (optional Archive principal override plus each handle's clearance/content-class mask) export both sides. A new checkpoint validates that Harness and ArchiveHost agree per handle before mutation and restores both before any archive_owned/lineage/stale-read decision. Both fields absent means a pre-P05 snapshot and migrates fail-closed to zero clearance/no classes; one side absent or mismatched is rejected. `hr-host` static recovered adoption applies the safe snapshot/current-plan intersection to both sides and verifies agreement; dynamic host-set credentials and downgrades persist in the snapshot.

PHASE49 item-label durability: item-level tables stay in the same durable archive SQLite authority; checkpoint JSON deliberately does not copy raw rows/audit/actor data. A single persistent `item_label_revision(id=1,revision)` row starts at zero when migrated and is bumped exactly once in each successful evidence-changing transaction: `label_item`, `label_content`, `publish` and `save_batch` (rolled back with the transaction; reads/restore never bump it). `ArchiveRef.item_labels: Option<ItemLabelEvidence>` stores only this `revision`, audit id maxima/counts/marker rows and a SHA-256 digest over marker-node classes/clearance, item rows and both audit tables. New checkpoint restore rejects a saved revision newer than the archive (older-archive rollback) and rejects any same-revision state differing from the digest (for example missing item rows or tampered marker/audit). A strictly newer revision is accepted because all label/edit operations written after the last checkpoint are durable archive authority; this avoids false refusal when a later legal node-only `label_content(remove/add)` or item-label change happens to keep the old max audit id skew. Old checkpoints without the optional field remain valid; missing rows with marker1/node bits still fail closed at runtime (`project_visible`, `label_content(remove)`, `load_for`/model gate) and raw nodes stay protected by the node union. Read-only `hr-host --recovery-check` (without `--recovery-resume`) validates the same `ArchiveRef.item_labels` rules against an SQLite `mode=ro&immutable=1` SELECT-only view using the shared `item_label_evidence_from_db` computation, without WAL/SHM/locks or checkpoint writes; explicitly resumed restore runs `check_archive`. See `kernel/tests/recovery_integrated.rs` for valid/newer legal update/same-revision tamper or missing row/old-archive rollback/old checkpoint None parity between plain check and resume. Tests: `kernel/tests/item_label_recovery.rs` (durable checkpoint/restart low request/SQL/projected public only, missing-row new checkpoint refusal plus legacy fail-closed restore, no-label old checkpoint compatibility, archive-version rollback refusal). Checkpoint JSON contains evidence only, never item content or label/audit row data; model SQL/tg cannot see the new tables.

## Committed payload encode memo (bounded MRU)

`history::Archive::save_batch` keeps a writer-connection-local, bounded MRU memo of the last `ENCODE_MEMO_CAPACITY = 2` payloads committed through that connection, held as the exact parsed `Arc<Value>` each was serialized from. The memo only optimizes the existing dedup path: a hit requires `serialization_exact` (same JSON text spelling and object order, never `Value` numeric equality) and reuses the committed `payloads.id`; a miss still runs `to_string -> DefaultHasher bucket -> SELECT id WHERE bucket=? AND body=? -> INSERT`. Payload text/format, schema, hash bucket, row ids, API, fsync/synchronous settings and commit visibility are unchanged.

`save_batch` starts from a clone of the last committed memo and publishes its working copy only after `tx.commit()` succeeds. Any error or rollback drops that copy and leaves the previously committed entries intact. Reopening an archive or recovering a writer opens a new `Archive`, therefore a fresh empty memo: ids do not cross connections. `payloads` is append-only in this codebase; a hit promotes its entry to most-recently-used, while entries beyond two are evicted and their extra `Arc`s released. Only the writer connection holds the memo (up to two additionally retained committed item `Arc`s per live writer); reader connections and the `Writer` progress/condvar, `await_writes` and WAL visibility path are untouched.

Tests: `kernel/tests/phase9_payload_memo.rs` (alternating heavy/light and host WAL visibility, byte-for-byte equivalence with a fresh no-memo connection, rollback non-publication, writer recovery) and the `history::encode_memo_tests` unit tests (bounded MRU promotion/eviction plus Arc release, fresh/reopened memo).
