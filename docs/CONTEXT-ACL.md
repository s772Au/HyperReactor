# 上下文编辑与查询的细粒度授权（T-C1）

本文说明 `kernel/src/history.rs` 的授权模型、算子权限矩阵、编辑索引结构和读己之写语义。实现与本文逐条对应，测试在 `kernel/tests/context_acl.rs`。

`Archive` 本身是可信宿主的句柄。没有显式调用者的入口（`save`、`load`、`edit`、`edit_field`、`select`、`grant`、`revoke_grant`、`label`）都是宿主操作，宿主是授权根。带 `who: &Principal` 的入口（`edit_as`、`edit_field_as`、`select_as`）对调用者做授权检查。现有入口的签名和语义不变。

## 1. 授权模型

### 1.1 身份

`Principal { id, ring, clearance }` 由宿主构造，宿主负责把内核 Handle 映射到身份。

- `Principal::host()`：可信宿主，不受授权记录约束；所有无 `who` 的入口以它行事。`host` 是保留 id。
- `Principal::new(id, ring, clearance)`：普通调用者。空 id 和 `host` 返回 `None`。
- `ring` 只是审计标签，**不参与任何数据授权判定**。Ring 0 的调用者没有显式授权时读不到 Ring 1 的私有节点。
- `clearance`（0–255）是调用者能触及的最高节点清除级别，与 Ring 无关。

### 1.2 节点标签

每个检查点带四个标签：

| 标签 | 列 | 来源 |
|---|---|---|
| 来源 Trigger | `trigger_id`、`run` | 保存时取自该轮来源，编辑节点继承来源节点 |
| Ring | `ring`（0/1/2） | 同上 |
| 创建者 | `creator` | `save` 为 NULL（宿主）；编辑节点为编辑者 id；宿主可用 `label` 改写 |
| 清除级别 | `clearance`（默认 0） | 宿主用 `label` 设定；编辑节点取来源链上的最大值 |

### 1.3 分支

节点的分支由 `edited_into` 决定：

- 普通节点（`edited_into` 为 NULL）：分支是它的 `parent` 链的根。
- 编辑节点（`edited_from` 非空、`parent` 为 NULL，内容自包含）：分支是 `edited_into` 指向的分支根。分支内编辑的 `edited_into` 是来源分支根，跨分支编辑是目标分支根。

`load` 仍然只展开 `parent` 链，不跟随 `edited_from`、`edited_into`。

### 1.4 授权记录

`grants` 表一行一条：

| 列 | 含义 |
|---|---|
| `holder` | 持有者 id |
| `verb` | `read` / `edit` / `write`，三者互不蕴含 |
| `scope` | `node`（恰好一个节点）或 `branch`（该分支全部节点） |
| `node` | `node` 作用域的节点 id，或 `branch` 作用域的分支根 id |
| `fields` | 仅 `read`：NULL 全部字段；旧版 JSON 字符串数组为 v1 顶层字面键；新版 tagged canonical JSON 对象为 v2 嵌套字段路径（见 §1.4，存储 TEXT 不变） |
| `issuer` | 发放者 |
| `derived_from` | 派生自哪条授权 |
| `at` | 发放时间（微秒） |

`Archive::grant` 只接受宿主发放；`write` 授权总是归一到分支根。相同记录重复发放返回已有 id（但待撤行不参与去重，重新授予会取得新 id）。`Archive::revoke_grant` 只接受宿主调用，走与 Host 相同的持久意图路径并级联删除 `derived_from` 指向它的授权（失败时 root 与派生行的意图都被记录，派生读行不会复活）；已发布的内容不回滚。

非宿主身份只能通过编辑创建节点。发布成功后，归档为编辑者写入两条节点级授权（`read`、`edit`，`derived_from` 为本次的编辑授权），使编辑者能读和继续修订自己的结果；宿主收回编辑授权时这两条一并消失。

**嵌套字段路径（PHASE142/Candidate3）。** `Archive::grant_paths(issuer, holder, Verb::Read, scope, node, paths)` 与 `ArchiveHost::grant_paths` 是宿主专用的新入口；旧 `grant(...)` 的 `fields: Option<&[&str]>` 仍是 v1 字面顶层键，绝不解析点号/反斜杠。新路径语法为点分字面对象键：未转义 `.` 分隔非空段；`\.` 表示键中的字面点、`\\` 表示字面反斜杠，其他反斜杠转义/尾随反斜杠非法；不做 Unicode 规范化/大小写折叠/trim，`*`/`?`/`[0]` 等只是字面键字符，绝不 wildcard/数组遍历/索引。段数 1..=8、单路径解码段字节和 ≤512 UTF-8 bytes、原始点分输入 ≤1024 bytes、每 grant 1..=64 paths；越界/空列表返回 `Invalid` 且在写库前拒绝。v2 以固定规范对象 `{"format":"hyperreactor.field-paths/2","paths":[["profile","name"],...]}` 存在既有 `grants.fields` TEXT（零 DDL）：host 输入规范化去重、按段 UTF-8 字节序排序并移除被同 grant 较短前缀覆盖的路径，语义等价 grant 产生同 raw/同 dedup id；v1 数组顺序/字节/raw 指纹完全保留。读取严格 fail-closed：tagged v2 必须 exact canonical（未知版本/额外字段/错误类型/非规范排序/重复/非规范空白/非法路径全部 `Error::Invalid`），绝不回退为 legacy/full；旧 v1 数组只作顶层字面键。v2 存储原文在解析前有 1MiB 上限（超出 `Error::Invalid` fail-closed）；该上限故意不作用于 legacy v1 数组：旧读取器/新读取器都按旧 `Vec<String>` 行为接受任意大小（受 SQLite 限制）的字符串数组作为字面顶层键，不把大数组误判为 full/丢弃，也不新增对旧数据的 widening/leak；新增嵌套路径输入本身只经 `grant_paths` 的规范 v2 路径编码。

**可见性/门控语义。** `Some(FieldAccess)` 永远 restricted（legacy/v1 或 v2 均不是 full）；`fields=None` 仍表示全部字段且 old union None-wins。多个 restricted grant 的 trie 取并集（终端路径授予当前整个值子树，包括对象/标量/null/数组保持不变；非终端只递归 JSON object，数组不展开放置，缺失键省略，空中间对象省略，终端空对象/数组保留；顶层非对象/无可见键的项丢行）。`select_as` 仅把投影后的 JSON 写入内存 items/body，SQL schema 仍只有 checkpoints/items/edit_index/grants，隐藏 sibling 不入库不出现于 json_extract/GLOB/错误；own-holder grants 只显示自己的原始 `fields` TEXT（v1 数组或 v2 opaque canonical JSON，不展平）。任何 restricted grant 仍使 non-host `may_read` false、`may_edit` false、`load_for` denied、edit/严格 edit_index 排除；clearance/content_classes/scope/revocation 检查先于字段投影。v1 `fields['profile']` 与 v2 `grant_paths(["profile"])` 同子树但 raw/row 不同，撤销一条另一条仍有效；v2 narrower 从不清减 legacy/unrestricted。

**降级边界。** 旧 811 读取器把 `fields` 解成 `Vec<String>`；存在 v2 行时旧读取器对解码失败 fail-closed（不授予 unrestricted/full），但旧二进制不支持 v2：升级后如要降级，必须恢复升级前备份或用新二进制先 revoke/migrate 全部 v2 grants，禁止假设旧代码忽略路径限制。pending checkpoint fingerprint 的 fields 也用同一格式序列化（legacy 数组形状不变，v2 为对象）；旧读取器同样 fail-closed。

### 1.5 判定

- 覆盖：`node` 授权只覆盖该节点；`branch` 授权覆盖所存分支根自身、沿 `parent` 的全部后代，以及 `edited_into` 指向覆盖内任一节点的编辑节点，并继续沿这些编辑节点向下传递（即 `cover` 的递归边：`parent` 子节点 + `edited_into` 指向覆盖内节点的编辑）。一个节点可被多个 branch 授权同时覆盖：例如 R 的 branch 授权覆盖 R→编辑节点 E（`edited_into=R`）→普通子节点 C（`parent=E`）→C 的后代，而 `branch_of(C)=E` 的 E 根 branch 授权也覆盖 E、C 及后代（`branch_of(E)=R`，所以 `grant(Scope::Branch, E)` 仍归一为 R；合法登记 E 根 branch 授权的入口是 `branch_of(C)=E` 的 C 等节点，存下的 `node=E`）。`authorized`、`select_as`、`may_read`、`load_for`、`edit_as`/`edit_field_as` 的 read/edit 全部按同一覆盖集合取授权并集；`into=Some(t)` 的 `write` 则按实际落点分支 `branch_of(t)` 的覆盖根判定（见 §2），不是按“覆盖 `t` 本身”的集合判定；`branch_of` 仍是规范分支标识，不因多个覆盖而改变。
- 清除级别：调用者 `clearance` 小于节点 `clearance` 时，授权不生效。
- 内容类别（P05/G-14）：节点 `content_classes` 位掩码必须是调用者 `allowed_classes` 的子集（`node_bits & !caller_bits == 0`）；否则即使有 `read`/`edit` 授权也不可见/不可编辑。清除级别与内容类别是 AND，两者同时满足才生效。
- 字段可见性：多条 `read` 授权同时覆盖一个节点时取并集；其中任意一条不限字段，则全部字段可见。节点级 `read`/`edit` 授权（含编辑发布时派生给创作者的 node 级授权）只覆盖该节点本身，不自动扩展到它的子节点或后代。
- 有效权限是授权的并集，没有隐含的拒绝规则；没有授权即无权。
- 缺失节点与存在但无权节点对非宿主统一拒绝：`may_read` 返回 `Ok(false)`；`load_for`、`edit_as`、`edit_field_as` 返回 `Error::Denied`（不会因节点不存在返回不同错误而泄露存在性）。宿主仍保留原来的 `Invalid`/`UnknownNode` 契约。

## 2. 算子权限矩阵

授权检查发生在读取归档内容之前。被拒绝的调用者得到 `Error::Denied`，不会读到内容，也不会产生节点、索引行或授权。

| 算子 | 作用单位 | 需要的授权 | 系统 / 开发者指令 | 工具调用与返回值 | 用户 / 助手文本 |
|---|---|---|---|---|---|
| `Keep(n)` | 整项或 Unicode 字符 | 编辑权 + 来源读权 | 可保留 | 可保留，成对保留 | 可保留 |
| `Delete(n)` | 整项或 Unicode 字符 | 同上 | 拒绝 `Protected` | 只删一侧导致 `Unpaired` | 允许 |
| `Edit(n, text)` | 整项或 Unicode 字符 | 同上 | 拒绝 `Protected` | 整项替换为 user 文本，不得留下孤立配对 | 允许 |

| 入口 | 需要的授权 |
|---|---|
| `edit_as(who, id, None, ops)`、`edit_field_as(who, id, None, …)` | `edit`（该节点）+ 不限字段的 `read`（来源链全部节点） |
| 同上，`into = Some(t)` | 另加 `write`：按实际落点分支 `branch_of(t)` 的覆盖根匹配（先 `locate(t)` 取规范分支 `branch`，再对 `branch` 求 `parent`/`edited_into` 的向上覆盖根 `up(branch)`；`up` 包含该分支的祖先 root）。write 并非“任意覆盖 `t` 的 branch 根”都能放行：`branch_of(E)=R`，所以 `into=Some(E)` 只由覆盖 R 的 Write grant（如 R 根）放行，E 根 Write 不放行（`up(R)` 不含 E）；`branch_of(C)=E`，所以 `into=Some(C)` 可由 E 根或 R 根 Write 放行（`up(E)={E,R,…}`）。见 §1.5。 |
| `select_as(who, …)` | `read`（节点），项按字段可见性过滤 |
| `edit`、`edit_field`、`select`、`save`、`load`、`grant`、`revoke_grant`、`label` | 宿主，无 |

来源链指：节点自身的 `parent` 链；节点是编辑结果时还包括它的 `edited_from` 的 `parent` 链。编辑会重新发布来源链的全部项，所以来源读权必须不限字段，否则受限读者能用自己的编辑把隐藏字段重新发布出来。

`edit_field` 另有既有约束：只能改 `role` 为 `user` 或 `assistant` 的项，`part` 必须是 `input_text`（用户）或 `output_text`（助手）块。

## 3. 编辑索引

每次成功的编辑在同一事务里写一行 `edit_index`：

| 列 | 含义 |
|---|---|
| `node` | 编辑产生的新节点 |
| `source` | `edited_from`，被编辑的节点 |
| `target` | `edited_into`，结果所属分支根 |
| `kind` | `items`（整项）或 `field`（字段） |
| `pos`、`part` | 字段编辑的项位置与内容块下标，整项编辑为 NULL |
| `ops` | 算子序列，JSON 数组，如 `[{"Keep":1},{"Edit":[2,"…"]}]` |
| `actor` | 操作者 id |
| `authority` | 授权来源文本：`edit=<id>@<发放者>;read=…;write=…`，宿主为 `host` |
| `edit_grant`、`read_grant`、`write_grant` | 放行本次编辑的授权 id，宿主为 NULL |
| `at` | 时间，微秒；默认墙上时钟，可用 `Archive::set_clock` 注入 |

被拒绝的编辑不写索引。时间戳只用于索引和授权记录，不影响调度。

索引通过受限只读 SQL 查询（`select` 或 `select_as`）：

    SELECT node, source, actor, at FROM edit_index WHERE actor = ?1 ORDER BY id
    SELECT node FROM edit_index WHERE at >= ?1 AND at <= ?2

可见性：

- `select`：行的新节点和来源节点都在宿主给定的范围内才可见；`target` 不在范围内时置 NULL。
- `select_as`：新节点和来源节点都必须能被调用者不限字段地读到才可见，因为算子序列里的替换文本可能引用隐藏内容。

## 4. 查询面

`select(allowed, …)` 与原来相同：只暴露 `allowed` 中的节点增量，越界的 `parent`、`edited_from`、`edited_into` 引用置 NULL，只读，限制函数、步数、行数和体积。

`select_as(who, …)` 的范围是调用者可读的节点，行为差异只有两点：

- 无权的节点不在 `checkpoints` 和 `items` 里。
- 受字段限制的项只保留获准的顶层键；不剩任何可见键的项、或不是对象的项，从结果中去掉。过滤发生在结果里，不是报错。

受限视图里的表：`checkpoints`、`items`、`edit_index`、`grants`。`select_as` 的 `grants` 只含调用者自己的授权记录；`select` 的 `grants` 为空，不向宿主范围内的读者披露其他持有者。授权范围也可用 `Archive::authorized(who, verb)` 取节点 id 列表，用 `Archive::grants_of(holder)` 取授权记录。

## 5. 读己之写

`Writer` 仍是异步的：`enqueue` 不等待磁盘事务。

- `Writer::wait_visible() -> Result<i64>`：等到本次调用之前已入队的点全部提交，返回已提交的最大节点 id 作为可见版本。此后任何连接都能读到 id 不大于该版本的节点。写入失败或线程异常退出时返回 `Error::Unavailable`，不会无限等待。
- `Writer::visible() -> i64`：不阻塞的当前可见版本。
- `Writer::finish()` 不变：等待排空并返回处理的点数。

入队与计数在同一把锁下完成，队列满而被拒绝的点不计数，所以 `wait_visible` 不会等一个从未入队的点。

保证范围：单写者；WAL 事务提交后其它连接立即可见；`finish` 正常关闭后重新打开仍能读到刚提交的内容。不保证：尚未提交的轮次、写入失败后的部分可见性（失败批次整体回滚）、多进程复制。实时路径 `SqlProgram` 的 `revision` / `min_revision` 不变。

`Archive::open` 现在设置 5 秒 busy timeout，允许在后台 `Writer` 活跃时打开第二个连接。

## 6. 兼容与迁移

- 现有入口签名与返回类型不变；`Error` 新增 `Denied`、`Unavailable`。错误语义除以下归一化外保持不变：非宿主对缺失节点的 `may_read` 返回 `Ok(false)`，`load_for`、`edit_as`、`edit_field_as` 返回 `Error::Denied`（与存在但无权节点一致，不泄漏存在性，见 §1.5）；宿主仍保留原有 `Invalid`/`UnknownNode` 契约。
- 旧库在 `Archive::open` 时自动补 `creator`、`clearance`、`edited_into` 三列并建立索引；旧行的 `creator` 为 NULL、`clearance` 为 0、旧编辑节点的 `edited_into` 为 NULL（自成分支）。
- 不新增依赖。
- 新增内部表 `grant_revocations`（由 `Archive::open` 自动 `CREATE TABLE IF NOT EXISTS`，旧库自动补 `root INTEGER NOT NULL DEFAULT 1`）：记录宿主撤销 grant 的持久意图与行指纹（root + 递归 `derived_from` 闭包行）；另有数据库旁侧车日志 `<archive.path>.revocations`（原子写 + fsync，主库被写锁占用时也能先持久意图；读侧在读取/解析/key 比较前强制原始文件 `metadata.len() ≤ 4MiB` 并以 `take(4MiB+1)` 封顶读取，保留 `entries ≤ 4096` 校验；超限/损坏同 key 文件令 `ArchiveHost::open` 与裸 `authorized/select_as` fail-closed，上限内异库 key 忽略），由 `ArchiveHost::open`/`Host::try_new` 加载并 fail-closed，主库可用时回收整闭包并清理两处意图。R1b 双存储故障边界：侧车写失败且主库事务无法开始/提交时无任何持久 intent，只返回 Err + 当前进程内存阻断，不承诺跨崩溃（详见 docs/ARCHIVE-HOST.md §13.3）。它们不属于模型可查询的受限 SQL 面（`select_as` 只暴露 `checkpoints`/`items`/`edit_index`/`grants`）；公开 `revoke_grant` 与 `ArchiveHost::revoke_grant_id(s)`/`revoke_reads_for` 均使用这一持久路径。

## 7. 复现

    cargo check --offline --all-features
    cargo test --offline --all-features --test context_acl --test history

测试覆盖：十一种越权或受保护的编辑均不产生节点、索引行和内容变化；跨分支编辑的两种权限组合；同一 SQL 在三种授权下的行数差异；Ring 0 无授权读不到 Ring 1 私有节点；三次编辑后按节点、操作者、时间范围查询索引；异步写入后立即可读、关闭重开后仍可读；旧库迁移。编辑分支多覆盖回归：`branch_grant_on_the_original_root_covers_children_of_an_edit_branch` 及同批新增用例覆盖 R 根/E 根 branch 授权并集与连续编辑（含重开）、node 授权边界、跨分支 `into` 的落点分支 write（含 `into=Some(E)` 的 E-root 拒绝 / R-root 放行）、clearance/content_classes/限字段门槛、撤销与 pending、缺失/无权不泄露存在性。

## 8. 边界

- 字段可见性：旧 `grant` 只到项顶层字面键；新 host-only `grant_paths` 支持受限嵌套对象路径（终端整值子树/数组 opaque、非终端不穿过数组、无 wildcard/索引/负规则；见 §1.4）。仍不支持完整 JSONPath/SQL路径表达式、数组部分投影或 deny/negative paths；非读门控仍是全有或全无。
- `select_as` 的范围上限仍是 4096 个节点，超限返回 `Limit`。
- 授权记录没有有效期和委托发放；只有宿主能发放和收回。
- `save` 写入的节点默认 `creator` 为 NULL，宿主需要时用 `label` 标注。

## 9. 历史节点锚点用的只读入口（T-ANCHOR）

`Archive` 另加四个只读入口，只增不改，供宿主在把某个节点当作一轮的起点之前做判定。它们不读任何项的内容，也不写归档：

| 入口 | 含义 |
|---|---|
| `key() -> [u8; 16]` | 本归档的标识：它存过的每个检查点上盖的存档标记。读者用它判断某个检查点的节点属于哪个归档 |
| `node(id) -> Result<Option<NodeInfo>>` | 节点的 `parent`、`edited_from`、`edited_into`、`trigger`、`ring`、`clearance`；没有这个节点时为 `None` |
| `chain(id) -> Result<Vec<i64>>` | 节点的结构前缀链，根在前，节点自己在最后；没有父节点的节点自成一链 |
| `may_read(who, id) -> Result<bool>` | `who` 能否不限字段地读该节点：`node` 读授权、或覆盖它的 `branch` 读授权，且 `clearance` 不低于节点的；限字段的授权不算；可信宿主对每个存在的节点为真 |

`Harness`（`kernel/src/harness.rs`）用它们实现 `C<id>` / `node:<id>` 锚点。调用者要能读锚定的节点**和它的前缀链上的每个节点**，因为前缀会把这些节点的项交给调用者——与 §2 编辑要求来源链可读是同一条规则；只授节点本身、祖先未获准的锚点被拒绝。Ring 方向另按内核的 `may_manage` 判定。授权通过之后前缀才用宿主入口 `load` 读出，被拒的调用者读不到任何内容。

前缀绑定不写归档：不裁剪时它就是归档自己的链，后续提交成为锚定节点的兄弟（自包含节点则是它的子节点）；按预算裁剪时是一个新的自包含根。裁剪后作为新根保存的节点 `creator` 为 NULL，但 `content_classes` 保留来源结构链与 `edited_from` 来源链的并集、`clearance` 保留最大来源值（首次 `save_batch` 从 trimmed CachePoint 携带的 provenance 写入，不因 `parent=None` 归零）；宿主需要时可显式重标。完整规则见 `docs/KERNEL.md` §2.1.1。

节点派生的前缀换手时走同一条规则：`new Tn` / `copy Tn` / `reincarnate Tn` 继承来源的前缀，创建者要能读该前缀的**每一种**来源，三种都要通过、不能只查一个：配方记的 `anchor_node`（锚定或继承时记下）与配置里的节点锚点文本各自连同它之前的每个节点，以及前缀在归档里的谱系（链上由本归档保存或载入的节点，用 `key()` 辨认；这一项没有可点名的锚定节点，只查链上的每个节点）。宿主从节点重装一条归档无法自证的前缀时，用 `Kernel::retarget_prompt_from` 传入来源节点；漏传按"非派生"处理。`new base` / `new self` 传递发出命令那一轮自己的上下文，不在此列。

## 10. 内容类别凭证与低权投影（P05 / G-14）

本节与 T-C1 的 clearance 与授权并集一起生效。旧库迁移后既有节点 `content_classes=0`、既有 Principal `allowed_classes=0`，既有行为不变。

### 10.1 位定义、Principal 与配置

- `history::ContentClass(pub u16)`：`NONE=0`、`SECURITY=1`、`PRIVACY=2`、`HEALTH=4`、`ALL=u16::MAX`，按位 OR 并集。名称只接受 `security`/`privacy`/`health`（trim、ASCII 小写）；未知名称报 `triggers[].content_classes[i]` 配置错误。
- `Principal.allowed_classes: ContentClass` 默认 `NONE`（失败关闭）；`Principal::new` 旧签名默认 `NONE`，`with_allowed_classes`/`with_classes` 设置，`allowed_classes()` 读取；`Principal::host()` 是 `ALL`。`History` 与 `ArchiveHost::Identities` 保存每句柄集合；`Host::set_content_classes(handle, mask)`、`Harness::set_content_classes`、`ArchiveHost::set_content_classes` 同步。`HostConfig::register_planned` 把 `triggers[].clearance`/`triggers[].content_classes` 写入该层，不进入 TriggerConfig/配方，因此不进入模型版本。撤销即时：运行时 set 后下一次推导即生效；已发在途请求不追回，下一轮 `host/llm.rs::start_at` 在请求前重新检查前缀。
- HostConfig 的 `triggers[].clearance`（0–255，默认 0）与 `triggers[].content_classes`（默认 []）是宿主字段，`HOST_TRIGGER_KEYS` 在计划阶段剥离；`tg get/new/set` 看不见也不接受这些字段。模型新建子实例默认 clearance 0/classes NONE，宿主必须显式赋权。

### 10.2 节点标签、迁移与审计

- `checkpoints.content_classes INTEGER NOT NULL DEFAULT 0`，旧库由 `Archive::open`/`migrate` 自动 `ALTER TABLE` 补列。`NodeInfo.content_classes`、`ArchiveHost::node` 可见。
- `find_at`/`find_write`/`cover`/`may_read`/`authorized` 在 clearance 后统一过滤类别：节点位必须是调用者 `allowed_classes` 的子集（AND 关系），缺位与缺权对非宿主统一 `Denied`/`NotAuthorized`，不泄漏存在/字段。
- 仅宿主可重标：`Archive::label_content(who,id,add,remove)`、`ArchiveHost::label_content`、`Host::label_content`。`after=((before|add)&!remove)`（remove 胜）；非宿主 `Protected`/`NotAuthorized`。每次成功调用都写 `content_label_audit` 的 `kind='label'`；`Host` 还发布 `EventKind::Other("content.labels.changed")`（node/before/added/removed/after 名称/actor）。旧 `label` 只改数值 clearance/creator，不能改类别。
- SQL 的 `checkpoints.content_classes` 列对已授权读者可见；受限 SQL 仍只允许 items/checkpoints/edit_index/grants，`content_label_audit` 与 `archive`/`payloads`/`segments` 是隐藏宿主面。`digest()` 包含新列和新审计表；拒绝的写不改 digest。

### 10.3 强制读取面

- `Archive::load_for(&self, who, id)`：非宿主沿 `lineage(id)` 的结构 parent 链逐节点 `may_read`（要求 clearance、类别子集、不限字段读权），任一拒绝/缺失统一 `Error::Denied`；宿主照旧 `load`。普通编辑/压缩发布节点时 `publish` 已把工作来源（结构链与 `edited_from` 来源链）的类别并集和最大 clearance 写入新节点本身，所以沿结构链的逐节点检查不会弱于来源；编辑入口的 `authorize` 仍在读取前检查 `edited_from` 来源链的完整读权。裸 `load` 仍是可信宿主/归档内部入口。
- `ArchiveHost::prefix_for(&self, who, node)` / `turn_prefix_for(&self, round, node)`：非宿主同样经 `load_for` 按结构 parent 链逐节点检查（语义如上；`publish` 已把工作来源类别/clearance 固结在编辑节点），拒绝/缺失统一 `ArchiveError::NotAuthorized`；`turn_prefix_for` 从 round 推导当前 Principal。裸 `prefix` 保持 host-only raw 语义。
- `Archive::select_as` / `ArchiveHost::sql_query`：读取行源由 `cover` 类别过滤；无权查询不返回含 canary 行（统一错误或空）。SQL 工具变化信号 `SqlSource`/`ChangeDetector`/`sql_subscriptions` 使用同一 Principal；撤类别后重建订阅/检测器不报告新的敏感变化。
- `Harness::bind` 使用 `load_for(&principal,node)`；`History::principal` 并入 `allowed_classes`。`C<id>`/`node:<id>` 锚点、`tg` 的读/编辑/创建都经同一过滤。
- 模型请求强制：`host/llm.rs::round_prefix_authorized` 在 `start_at` 构建请求前检查 recipe point 及谱系上每个节点的 `prefix_for`；绑定后撤类别、撤 clearance 或撤读权，下一轮直接失败（`input assembly failed: history prefix is not authorized for this principal`），不调用 ModelTransport；在途已发请求不追回。

### 10.4 继承与不可降级

- 普通 `publish`（`edit_as`/`edit_field_as`/`ArchiveHost::edit`）：新编辑节点 `content_classes` 为自身 parent 链与 `edited_from` 来源链全部类别的并集；`clearance` 取链上最大。替换文本/删除/重写/压缩都不能洗白；原节点不变。
- `save_batch`/`ArchiveHost::save`/`commit` 保存的续轮节点继承父节点/当前 head 的类别；模型续轮 commit、锚定后续轮、预算压缩派生链都不低于源。高权非宿主可编辑/压缩，但继承规则不降类别；给低权看须宿主显式重标或投影。

### 10.5 宿主低权投影

`Archive::project_context(&mut self, host_who, source, ops:&[history::Op]) -> Result<i64>`（`ArchiveHost::project` 仅宿主）从 source 生成自包含新节点：宿主授权/读取后按 ops 保留/删除/替换（system/developer 保护、配对标验同编辑），发布时 `parent=NULL`、`edited_from=source`、`edited_into=source 分支根`、`content_classes=0`、`clearance=0`；`creator` 列实际写入 `Principal::host().id`（即字符串 `host`，不是 SQL NULL）；原节点/链字节与标签不变。审计 `kind='projection'`（before=继承集、after=0、removed=before、actor=host）。失败操作不写节点/审计。

宿主随后给低权 Principal 对投影节点的读权即可；低权 `C<source>` 锚点/`prefix_for` 仍拒绝，`C<projection>` 可绑定并由模型请求读取。投影中的脱敏文本由宿主在 ops 中明确给出。

### 10.6 未闭与边界

- item 级自动混合脱敏未闭：同一节点普通项与敏感项不自动拆分/局部抹除，必须由宿主投影或拆节点标注；本任务不自动识别敏感内容。
- 旧浏览器桥（`browser.rs` legacy edit）只改为宿主 `load_for(&Principal::host(), ...)`，未接正式 HostConfig 身份集合，整体仍按可信宿主边界，不声称具有模型类别隔离。
- 模型/宿主创建的子实例不隐式继承宿主凭证（默认 clearance 0/classes NONE）。成功锚定/继承时，Harness 会给子句柄对继承前缀的归档节点发只读节点授权；Host 对动态子实例后续 authored/裁剪前缀节点也只读授权（不授予继承分支的 Edit）。类别与 clearance 仍按子实例自身值检查：带标签节点在子类默认 NONE/clearance 0 时仍被拒绝，须宿主显式 `set_content_classes`/`set_clearance` 赋权，且绝不会静默继承宿主类别。
- 未新增自动摘要器/自动脱敏器；压缩与投影来自显式调用者意图。

## PHASE48 item-level mixed-content privacy (additive first slice)

- **Explicit host-only item labels**: `Archive::label_item(who,node,pos,add,remove)` (ArchiveHost/Host wrappers too) labels a zero-based logical item position of a leaf node view. Only `Principal::host()` may call it; model tg/SQL/config cannot. First call inherits every existing `node.content_classes` bit into all positions (for example a prior host `label_content(SECURITY)` is never silently turned public), sets `checkpoints.item_labeled=1`, then applies the requested add/remove; every call writes `item_content_label_audit`, node-union changes also write `content_label_audit(kind='item_label')`, Host emits `content.item.labels.changed`. No classifier or automatic guessing: unlabeled views keep old behavior exactly.
- **Node union is a lower bound**: an item bit ORs into `checkpoints.content_classes` in the same transaction; `label_content(remove)` validates complete item rows first (marker=1 with missing/incomplete rows returns `Invalid` before any mutation, never treats them as public) and is clamped to `OR(item_content_labels)`. Host must first clear item labels (audited) and then explicitly relabel the node. Leaf-only labeling rejects stale ancestor views and leaves digest unchanged.
- **Storage/migration**: additive `checkpoints.item_labeled INTEGER NOT NULL DEFAULT 0`, tables `item_content_labels(node,pos,content_classes)` and `item_content_label_audit(...)`. Old DBs migrate zero; old binaries ignore the new tables/column. Digest covers both tables and the marker column. Restricted model SQL schema excludes label/audit tables; SQL/RLIKE only sees cp rows admitted by node union.
- **Inheritance**: item-level `edit_as` maps labels via splice (Keep preserves, Delete removes, Edit replacement inherits the union of consumed original labels; field edits keep labels); compaction uses the same edit path. `save_batch` copies marker and every row (including zeros) from the parent view and appends zero rows for new delta items; node classes remain inherited as before. Text replacement cannot wash labels.
- **`project_visible(who,source,allowed,marker)`** is host-only. It requires an explicitly labeled view with complete rows: keeps items whose label is contained in `allowed`, replaces other non-protected items with the inert user marker (sensitive system/developer -> Protected; broken tool pair -> Unpaired), publishes a self-contained node (`parent=NULL, edited_from=source, clearance=0`) with `content_classes = union(kept labels)`. `allowed=NONE` yields a clean public node. Unlabeled views, marker=1 views with missing rows, and views whose `node.content_classes` contains bits not covered by item rows all fail closed; nothing is auto-projected. Host then grants low Read on the new node. Existing host-explicit `project_context` clears output item labels/node classes because its ops/markers are the sanitation authority; source stays untouched.
- **Checkpoint/recovery (PHASE49)**: the additive item tables/marker stay in the durable archive DB; a single persistent `item_label_revision` row is bumped exactly once per successful evidence-changing transaction (`label_item`, `label_content`, `publish`, `save_batch`), migrated archives start at revision0 and reads/recovery never bump it. Checkpoint JSON adds only `ArchiveRef.item_labels` evidence (that revision, audit max/counts/marker rows, SHA-256 digest over labeled node bits/rows/audit; no raw item/label/audit bodies). New checkpoints reject older-archive revision rollback and same-revision digest mismatch; newer revision is archive authority (a legal later node-only remove/add or item change cannot be misjudged by skewed audit-id maxima). Old checkpoints without the field remain readable; missing rows marker=1/node bits stay fail-closed at runtime (raw node union protected, `project_visible`/`label_content(remove)` reject). Tests: `kernel/tests/item_label_recovery.rs` (incl. exact R1 revision counterexample) plus existing content/Archive/P08 suites.
- **Boundaries**: item labels are classes only (clearance remains node-level); leaf-only retroactive labeling; conservative replacements stay sensitive until host relabel/projection; no automatic mixed-string sanitizer, classifier or encryption. Tests: `kernel/tests/item_mixed_privacy.rs` (Archive labels/projection/edit/SQL/revocation/rollback/migration + formal Host actual-request test) and existing `content_classes.rs`. **PHASE122 operator path:** explicit host-only management is exposed as `hr-host privacy label-node|label-item|project-visible|show-projection`; see [PRIVACY-OPERATOR-CLI.md](PRIVACY-OPERATOR-CLI.md). It calls the same APIs under `Principal::host()` with explicit class names/marker/allowed mask and fixed non-leaky diagnostics; it adds no classifier, implicit labels, policy bypass or raw-source readback, and `show-projection` only reads nodes proven by durable projection audit + metadata and covered by the operator's explicit allowed classes.
