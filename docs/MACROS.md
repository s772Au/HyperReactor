# 宏（Macro）：定义、校验、版本化授权与步骤调度

本文与 `kernel/src/macros/` 的实现一一对应。宏是 Ring 1（或 Ring 0）把“Trigger + 程序 + LLM + 条件分支”封装成的具名函数：带参数、带版本、带效果范围与预算，发布给 Ring 2 调用；Ring 2 只能调用已发布且获授权的宏。

本任务只做内核侧：定义、校验、注册表、版本化授权与步骤调度。步骤通过 `StepHost` trait 交给宿主执行；`macros/step_host.rs` 提供了不依赖宿主的执行器 `KernelStepHost`（第 10 节）。真实宿主接线（设备桥、模型轮、宏专用提示、模型意图、Trigger 目标）和 `tg` 的 `define` / `run` 语法由统一宿主集成线完成。`kernel/src/executor.rs` 里现有的 Ring 2 受限执行与 `run_macro` 行为不变。

模块划分：

| 文件 | 内容 |
|---|---|
| `macros/def.rs` | 定义语言：类型、参数、步骤、模板、谓词、范围、预算、寿命、动作固有权限表 |
| `macros/validate.rs` | 发布前校验与执行计划（`compile`） |
| `macros/registry.rs` | 发布、退役、查询、可见性、寿命计数、批准者名单 |
| `macros/grant.rs` | 版本化授权（Use / Manage / ManageManage） |
| `macros/run.rs` | 调用、步骤调度、失败语义、`StepHost` 接口、调用记录回收 |
| `macros/cancel.rs` | 宏系统与 `programs::Cancellation` 之间唯一的适配点（`Cancel` trait + `Token`） |
| `macros/step_host.rs` | 宏步骤执行器：`KernelStepHost`、三个宿主接口（`EffectSink` / `ModelStep` / `TargetResolver`）、权限交集、取消、不重放（第 10 节） |

## 1. 定义语法

定义是纯数据（JSON）。未知字段一律拒绝，不做静默丢弃。

```json
{
  "id": "order.pay",
  "version": 3,
  "name": "pay the current order",
  "description": "确认当前订单并点击支付按钮",
  "owner": "T7",
  "ring": "supervisor",
  "params": [
    {"name": "label", "ty": "text", "required": true, "description": "按钮文字"},
    {"name": "filter", "ty": "map", "required": false}
  ],
  "returns": "bool",
  "steps": [
    {"id": "find", "after": [], "rights": ["run"],
     "output": {"name": "candidate", "ty": "object_ref"},
     "body": {"kind": "program", "program": "17", "function": "find", "args": {"label": {"$param": "label"}}}},
    {"id": "decide", "after": ["find"], "rights": [],
     "body": {"kind": "branch",
              "predicate": {"cmp": {"op": "eq", "left": {"$step.ok": "find"}, "right": true}},
              "then": ["click"], "otherwise": ["notify"]}},
    {"id": "click", "after": [], "rights": ["hid"],
     "body": {"kind": "effect", "op": "click",
              "target": {"$set": {"kind": "button", "where": {"$param": "filter"}}},
              "args": {}, "resources": ["pointer"], "high_risk": true}},
    {"id": "notify", "after": [], "rights": ["signal"],
     "body": {"kind": "signal", "route": "orders", "payload": {"why": "not found"}}},
    {"id": "done", "after": ["decide"], "rights": [],
     "body": {"kind": "return", "value": {"$step.ok": "click"}}}
  ],
  "effects": {"actions": ["click"], "resources": ["pointer"], "max_effects": 4, "allow_high_risk": true},
  "data_scope": {"services": ["shop"], "origins": ["https://shop.test"], "denied_origins": [], "read_only": false},
  "budget": {"max_model_rounds": 0, "max_program_calls": 4, "max_effects": 4, "max_wall_ms": 2000, "max_steps": 16},
  "lifetime": {"ttl_ms": 600000, "max_invocations": 1000},
  "required_rights": ["hid", "run", "signal"]
}
```

### 1.1 字段

| 字段 | 含义 |
|---|---|
| `id`、`version` | 宏编号与版本。版本从 1 开始；`(id, version)` 唯一 |
| `name`、`description` | 显示名与说明 |
| `owner` | 作者标签，仅作记录；授权一律以调用者身份为准，不信任这个字段 |
| `ring` | 宏所属 Ring：`system` / `supervisor` / `reactor` |
| `params` | 参数表：`name`、`ty`、`required`、`default`、`description` |
| `returns` | 返回值类型 |
| `steps` | 步骤表，见 1.3 |
| `effects` | 效果范围：允许的动作、资源、效果数量上限、是否允许高风险效果 |
| `data_scope` | 数据范围：服务、来源、禁止来源、是否只读、字节上限 |
| `budget` | 一次调用的预算，见第 6 节 |
| `lifetime` | 寿命：TTL（毫秒，自发布起算）与最大调用次数 |
| `required_rights` | 宏声明的权限位全集，**必须等于全部步骤权限的并集**（第 2 节） |

上限：步骤 64、参数 16、宏编号 64 字节、步骤与参数名 48 字节、显示名与标签 64 字节、说明 1024 字节、每个计数器 64、墙钟 600000 毫秒、调用次数 10⁹。

### 1.2 类型

`ValueType`：`bool`、`int`、`float`、`text`、`point`、`object_ref`、`list`、`map`、`any`。

- `int` 只接受整数；`float` 接受整数与小数；`point` 接受 `{"x": n, "y": n}` 或 `[x, y]`（有限数）。
- `object_ref` 接受非空字符串：宿主签发的追踪引用。
- `any` 接受一切。

参数默认值：`object_ref`、`list`、`map`、`any` 四种类型**不得有默认值**（`DefaultNotAllowed`）：默认值可以把一个固定对象或集合偷渡进定义，而目标必须由调用者当场提供。

### 1.3 步骤

每个步骤：`id`（唯一）、`after`（必须已成功的前置步骤）、`rights`（该步骤需要的内核权限位）、`output`（可选，发布给后续步骤的具名类型结果）、`body`。

| `body.kind` | 字段 | 必须声明的权限位 |
|---|---|---|
| `effect` | `op`、`target`（可选）、`args`、`resources`（非空）、`high_risk` | 该动作的固有权限（见下表） |
| `program` | `program`、`function`、`args`；输出名取 `Step.output` | `run` + `signal`（调用程序等价于向程序 Trigger 发信号；发布者与步骤必须同时声明二者） |
| `signal` | `route`、`payload` | `signal` |
| `branch` | `predicate`、`then`、`otherwise`（步骤 id 列表） | 无（内核内部步骤） |
| `model` | `prompt`、`effort`、`tools`、`inputs`；本任务只校验与占位 | `inference` |
| `return` | `value` | 无 |

一个宏有且只有一个 `return` 步骤。

动作固有权限表（`def::intrinsic_rights`）。步骤声明的 `rights` 必须**包含**这些位，`required_rights` 必须等于全部步骤权限的并集；表里没有的动作不能使用（`UnknownAction`）。测试 `the_action_table_matches_the_kernel_builtins` 把它与 `entries::Builtin` 逐项核对，内核改了映射会让测试失败而不是静默放宽。

| 动作 | 固有权限 |
|---|---|
| `click`、`dblclick`、`fill`、`press`、`key_down`、`key_up`、`hold_key`、`hold_button`、`move`、`drag`、`scroll`、`hover`、`focus`、`type` | `hid` |
| `virtual_click` | `virtual` |
| `speak` | `tts` |
| `display` | `hud` |
| `announce` | `tts` + `hud` |
| `capture` | `view` |
| `any`、`track` | `hid` + `view` |

### 1.4 模板与占位符

模板就是 JSON，占位符是“只有一个键”的对象：

| 写法 | 含义 |
|---|---|
| `{"$param": "名字"}` | 调用者传入的参数 |
| `{"$step": "步骤 id"}` | 该步骤的输出；引用它的步骤必须等它成功 |
| `{"$step.ok": "步骤 id"}` | 该步骤是否成功；引用它的步骤等它到达终态即可 |
| `{"$set": <查询>}` | 动态集合，只允许出现在 `effect.target` 里，由宿主在执行时解析 |

读取 `{"$step": id}` 的步骤隐含依赖该步骤成功；读取 `{"$step.ok": id}` 的步骤隐含依赖它到达终态。被分支点名的步骤隐含依赖该分支先做出决定。三类隐含依赖与 `after` 一起参与成环检查，所以任何引用在步骤开始时都已确定。

### 1.5 谓词

```json
{"cmp": {"op": "gt", "left": {"$step": "check"}, "right": {"$param": "threshold"}}}
{"exists": {"value": {"$param": "label"}}}
{"and": [ ... ]}   {"or": [ ... ]}   {"not": { ... }}
```

`op` 取 `eq`、`ne`、`lt`、`le`、`gt`、`ge`。`eq` / `ne` 对任意 JSON 值成立；其余只比较两个数或两个字符串，类型不可比时分支步骤失败（`BadPredicate`），不做静默的 false。`exists` 表示值存在且非 null。`and` / `or` 至少一个子项。

### 1.6 效果范围、数据范围与风险

- `effects.actions`：允许的动作名；`effects.resources`：允许的资源名（如 `pointer`、`keyboard`、`voice`）；`effects.max_effects`：一次调用的效果上限；`effects.allow_high_risk`：范围是否含高风险效果。效果步骤必须声明至少一个资源，且每个资源都在范围内。
- 风险分级由定义作者在步骤上声明（`high_risk`）。内核不认识“支付”“发消息”的语义，只做强制：高风险步骤必须落在允许高风险的范围里，且发布需要批准（第 3 节）。
- `data_scope` 由宿主执行：内核把它随每个效果、程序、模型请求交给宿主，自己不判断来源、域名或字节数。宿主接线时必须把它与调用者自己的范围求交。

## 2. 发布前校验

`compile(def)` 通过才允许发布；任何一条不满足，整条定义拒绝，不产生注册记录。发布路径上没有任何会 panic 的下标或 `unwrap`：分支点名未知步骤返回 `UnknownStep`，测试 `malformed_definitions_never_panic` 用固定种子生成 600 组定义（半数由合法定义随机破坏而来），断言发布与调度都不 panic。

| 规则 | 拒绝（`Invalid`） |
|---|---|
| 编号、显示名、标签、说明、版本合法 | `BadId` / `BadName` / `BadOwner` / `BadDescription` / `ZeroVersion` |
| 参数不超过上限、名字合法、唯一 | `TooManyParams` / `BadParamName` / `DuplicateParam` |
| 必填参数不带默认值；对象 / 集合类参数不带默认值 | `RequiredWithDefault` / `DefaultNotAllowed` |
| 默认值类型与声明一致 | `DefaultType` |
| 至少一个步骤、不超过上限、步骤 id 合法且唯一 | `NoSteps` / `TooManySteps` / `BadStepId` / `DuplicateStep` |
| `after`、分支两侧、占位符引用的步骤存在 | `UnknownStep` |
| 依赖图（含隐含依赖与分支门）无环 | `StepCycle` |
| 预算字段在范围内 | `BadBudget` |
| 声明了某类步骤，预算却不给这类留额度 | `BudgetMissing` |
| 动作在固有权限表里；效果步骤声明的资源非空且在 `effects` 内 | `UnknownAction` / `ResourceOutOfScope` |
| 效果动作在 `effects.actions` 内 | `EffectOutOfScope` |
| 高风险步骤落在允许高风险的范围里 | `HighRiskOutsideScope` |
| 步骤声明了它那一类固有的权限位 | `RightsMissing` |
| 步骤权限位是 `required_rights` 的子集 | `RightsOutsideScope` |
| `required_rights` 恰好等于步骤权限的并集 | `RequiredRightsMismatch` |
| 效果目标是结构化动态目标（见下） | `FixedTarget` / `TargetType` / `TargetParamWithDefault` |
| 模板写法合法、`$set` 只出现在效果目标里、引用的参数存在 | `BadTemplate` / `UnknownParam` |
| `{"$step": id}` 引用的步骤声明了输出 | `StepWithoutOutput` |
| 谓词可解析、比较两侧类型可比 | `BadPredicate` |
| 分支至少一侧有步骤 | `BadBranch` |
| 范围、数据范围、寿命字段合法 | `BadScope` / `BadDataScope` / `BadLifetime` |
| 有且只有一个 `return` 步骤 | `NoReturn` / `AmbiguousReturn` |
| 返回值静态类型与 `returns` 匹配 | `ReturnType` |

### 2.1 效果目标：结构性规则

固定编号跨轮可能指向不同目标（审计 C08），所以目标不是“黑名单键名 + 至少一个占位符”，而是结构规则：

1. 整个 `target` 必须**恰好是一个占位符对象**：`{"$param": 名字}`、`{"$step": 步骤 id}` 或 `{"$set": 查询}`。任何别的形状（字面量、数组、多个键、`$step.ok`）一律 `FixedTarget`（`$step.ok` 报 `BadTemplate`）。
2. `{"$param": 名字}`：参数必须存在、**不能带默认值**（`TargetParamWithDefault`）、类型必须是 `point` / `object_ref` / `list` / `map`（`TargetType`）。
3. `{"$step": 步骤 id}`：步骤必须声明输出，输出类型同上。
4. `{"$set": 查询}`：查询里**不得出现数字字面量**、**不得出现含数字的字符串**、**不得出现 `id` / `object` / `observation` / `index` / `node_id` 等编号键**；查询里的占位符只能是 `$param`，且参数类型必须是 `list` 或 `map`。
5. 参数默认值规则（1.2）再兜一层：对象 / 集合类参数根本没有默认值。

运行期由 `StepHost::resolve_target` 把模板解析成当轮的目标引用；返回 `Ok(None)` 表示本次没有目标，该步骤标记 `Skipped(NoTarget)`，不提交效果。`KernelStepHost` 不走这条：它把 `Ok(None)` 也当作解析失败（`StepError::Failed`），所以空集合、消失的对象、失效的追踪引用都让步骤失败，见 10.2。

## 3. 注册表、版本与批准

```rust
registry.publish(caller: Option<&Turn>, def, now) -> Result<(), Reject>
registry.publish_approved(def, now) -> Result<(), Reject>          // 宿主专用
registry.set_approver(principal, enabled) -> bool                  // 宿主专用
registry.retire(caller, grants, id, version, now) -> Result<(), Reject>
```

`publish` 的规则：

1. 只有 Ring 0 与 Ring 1 能发布；Ring 2 被拒（`RingNotAllowed`）。
2. 任何调用者都不能把宏的 Ring 抬到自己之上（`may_create`）。
3. 整条定义通过校验（`Invalid`）。
4. 范围含高风险效果时必须**已被批准**：宿主自己发布（`caller = None`）即批准；Trigger 只有在它是 Ring 0 **且**宿主用 `set_approver` 授权过时才被接受。没有任何“批准标志”参数可供调用者自封——`publish_approved` 与 `set_approver` 都不带调用者参数，Trigger 的轮次在结构上够不到它们。宿主 `set_approver(principal, false)` 会永久撤销该 Ring 0 已发布高风险版本的批准：后续新调用与新授权被 `ApprovalRevoked` 拒绝，在途调用取消，已派发效果只结算一次、不重放；重新加入批准者名单只允许将来发布新版本，不复活旧版本。
5. `(id, version)` 已存在则 `Duplicate`。

发布后的版本不可变：改动就是新版本。**同一 id 的新版本不继承旧版本的任何授权**——授权钉在 `(id, version)` 上；退役也不释放版本号。

`retire`：宿主可退役任何版本；Trigger 必须持有该版本上存活的 `manage` 授权（`NotRetirable`）。退役后不再接受新调用与新授权，并取消该版本的在途调用。`list_visible(caller)` 返回调用者“被授权的、自己发布的、自己的 Ring 能管理的”未退役版本。

## 4. 版本化授权

授权对象是 `(持有者, 宏 id, 版本, 级别)`，语义与 `contract::perm` 一致：

- 三级独立：`use`（调用）、`manage`（授予和收回自己发出的 `use`，以及退役）、`manage_manage`（授予和收回 `manage`，只能由宿主签发）。管理权不含使用权。
- 不能给自己授权（`SelfGrant`）。
- 签发 `use` 需要自己持有同版本的 `manage`；签发 `manage` 需要 `manage_manage`；`manage_manage` 只有宿主能签发。
- 授权受 Ring 方向约束：签发者的 Ring 必须能管理宏的 Ring。**宏的 Ring 由授权存储从注册表读取**（`GrantStore::grant` 接收 `&Registry`，不再有 Ring 参数），调用者无法声称一个更宽的 Ring；未知宏返回 `UnknownMacro`。
- 同一 `(持有者, 版本, 级别)` 已有存活授权时拒绝（`Duplicate`）。
- 只能收回自己签发的授权（`NotIssuer`），且收回时自己仍须持有上一级管理权。
- 撤销上游授权，下游授权在同一次调用里级联失效。
- 记录只撤销、不删除，编号与撤销令牌都不复用：**重新授权不会复活旧调用**。

调用宏需要调用者在该版本上的存活 `use` 授权。

## 5. 调度与失败语义

```rust
runner.invoke(caller: &Turn, id, version, args, now) -> Result<InvocationId, Reject>
runner.advance(authority, host, id, now) -> Result<Progress, Reject>
runner.settle(authority, host, id, ticket, result, now) -> Result<Progress, Reject>
runner.cancel(id, reason, now) -> Result<(), Reject>
runner.reap(now) -> usize
```

- `invoke` 依次检查：调用轮未取消、版本存在且未退役、调用者持有该版本的 `use` 授权、参数类型、寿命（TTL 与最大调用次数）。它把授权令牌、版本令牌、调用轮的取消令牌绑成一个取消令牌（`Cancel` trait），取消、撤权、退役都会在下一次步骤前生效。调用返回前会 `reap` 一次，回收过期的调用记录。
- `advance` 启动所有就绪步骤；`settle` 报告宿主先前接受的步骤结果。两者都返回 `Progress { started, finished, outcome }`。时间是注入的，运行器不睡眠、不阻塞。
- **依赖顺序**：`after` 与 `{"$step": id}` 引用要求前置步骤已成功；`{"$step.ok": id}` 要求前置步骤已到终态；被分支点名的步骤等分支决定。
- **并行**：同一波里所有就绪步骤一次性交给宿主，宿主自行并行执行；步骤可以同步返回 `Submission::Done`，也可以返回 `Submission::Accepted` 之后再 `settle`。
- **每步复查**：每个步骤开始前重新读取调用者是否仍然有效、授权是否被撤销、版本是否退役、调用者当前权限是否仍覆盖该步骤，且该步骤的权限必须落在宏声明范围内；带目标的效果在 `resolve_target` 之后、真正提交前再查一次（提交点复查）。有效权限是“调用者当前权限 ∩ 宏声明范围”，步骤权限由固有权限表强制非空且不小于动作所需，**宏不能放大调用者权限**；不满足时步骤被拒（`StepFailure::Denied`），不是降级执行。
- **返回不截断波次**：返回步骤完成时，同一波里其余就绪步骤照常提交（它们要么当场完成，要么被标记为 `StepStatus::Cancelled` 并取消宿主持有的令牌）；之后才就绪的步骤不再开始（`Skipped(Aborted)`）。
- **失败、超时、预算耗尽、取消**：未开始的步骤不再开始；依赖失败步骤的步骤标记 `Skipped(DependencyFailed)`；分支另一侧的步骤标记 `Skipped(BranchNotTaken)`；宿主还握着的步骤标记 `Cancelled`，宿主可以继续 `settle`（结果记录在案，不改变调用结果）。已经交给宿主的步骤不回收，由宿主按它收到的取消令牌处理。
- **不重复提交**：一个步骤只会被交给宿主一次；同一张票据二次 `settle` 被拒（`AlreadySettled`），伪造票据被拒（`UnknownTicket`）。
- **步骤输出按声明类型校验**：宿主给出的值必须符合 `Step.output.ty`，否则该步骤失败（`StepFailure::BadOutput`），后续依赖它的步骤照常跳过。
- **结果**：`Returned(value)`（按 `returns` 交付）、`Failed(Failure)`（`Step` / `Unreachable` / `Timeout` / `Budget`）、`Cancelled(CancelReason)`（`CallerCancelled` / `GrantRevoked` / `Retired` / `Host`）。`report(id)` 给出每一步的状态与消耗计数。
- **记录回收**：已结束的调用记录保留 `RETENTION_US`（60 秒）且总数不超过 `MAX_RETAINED_INVOCATIONS`（256）；更早结束的先丢，仍在运行的调用永不丢弃。`reap(now)` 返回丢弃数量。

`Authority` trait 是调用者权限的实时视图，内核自身实现它（`Kernel::permits`）。宿主把 `&Kernel` 传给 `advance` / `settle` 即可。

## 6. 预算

| 字段 | 含义 | 拦截点 |
|---|---|---|
| `max_steps` | 一次调用启动的步骤数上限，必须 ≥ 1 | 运行期计数（`Budget(Steps)`） |
| `max_effects` | 效果数上限，与 `effects.max_effects` 取小 | 运行期，提交给宿主时计数 |
| `max_program_calls` | 程序调用数上限 | 运行期 |
| `max_model_rounds` | 模型轮数上限；含模型步骤的宏必须大于 0 | 发布时要求大于 0；运行期计数 |
| `max_wall_ms` | 一次调用的墙钟上限 | 运行期，`now` 超过截止时刻即 `Timeout` |

发布时只要求各字段在范围内，并要求**声明了某类步骤就必须给这类留出额度**（`BudgetMissing`）；宏没用到的类别可以把额度留在 0。声明步数与预算的比较不在发布时做：分支可能让一条路径用不到全部步骤，声明数不是一次调用的消耗量，四类计数都在运行期拦截。预算耗尽时结果为 `Failed(Budget(种类))`，未开始的步骤不再开始。

## 7. StepHost 接口

```rust
pub trait StepHost {
    fn effect(&mut self, request: EffectRequest) -> Result<Submission, StepError>;
    fn program(&mut self, request: ProgramRequest) -> Result<Submission, StepError>;
    fn signal(&mut self, request: SignalRequest) -> Result<Submission, StepError>;
    fn model(&mut self, request: ModelRequest) -> Result<Submission, StepError> {
        Err(StepError::ModelUnavailable)          // 本任务没有模型实现
    }
    fn resolve_target(&mut self, request: TargetRequest)
        -> Result<Option<ResolvedTarget>, StepError> {
        Err(StepError::Unsupported { capability: "resolve_target" })
    }
}
```

- 每个请求带 `invocation`、`ticket`、`step`、该步骤的有效权限位、取消令牌（效果、程序、模型请求还带 `data_scope`）。
- `resolve_target` 的 `query` 是代入 `$param` / `$step` 之后的模板，`{"$set": ...}` 节点原样保留，由宿主解析成动态集合。
- 正式宿主 `MacroStepHost` 在解析 `{"$set": ...}` 时要求调用方持有 `view` 与 `hid` 权限且帧证据仍有效：支持从当前有效 `CandidateSnapshot` 按 `kind` / `label` / `ids` / `where` / `all` 解析为对象目标。点击效果可选 `task` / `scope`，由 `TargetSet` 提供去重、租约与隔离账本。拖拽效果暂不接受 `task` / `scope`，宿主会显式拒绝该组合。也支持按 `track` / `algorithm` / `version` 从实时跟踪绑定解析为物理坐标点；无匹配或观测过期时返回 `Ok(None)`（`Skipped(NoTarget)`）。
- `Submission::Done(value)` 表示当场完成；`Submission::Accepted` 表示宿主接手，之后用 `settle` 报告结果。
- `StepError`：`Unsupported`、`ModelUnavailable`、`Rejected`、`Failed`、`Uncertain`。不确定的步骤不重放（不变量 I7）。

`macros/step_host.rs` 的 `KernelStepHost` 是这一接口的实现：程序、信号步骤直接走内核，效果、模型、目标解析走三个宿主接口，见第 10 节。

## 8. 取消令牌的适配点

宏系统只通过 `macros/cancel.rs` 的 `Cancel` trait 与 `Token` 别名接触 `programs::Cancellation`：其余模块只调用 `Token::fresh()`、`Cancel::linked`、`Cancel::cancel`、`Cancel::cancelled`。若 `programs.rs` 改了令牌类型、可见性或父令牌递归语义，只有这一个文件需要跟进，且宏的“撤权 / 退役 / 取消轮次 → 取消在途调用”测试会直接失败，不会静默失效。

## 9. 限制与未做

- （历史：T-MAC1 任务范围）宿主侧接线、宏专用提示、模型意图、Trigger 目标与 `tg` 的 `define` / `run` 语法最初不在本任务。后续 W3 已接入统一宿主，直接宏目标见第 12 节。
- 模型步骤在通用 `StepHost` 上仍是占位：没有模型实现时返回明确的 `ModelUnavailable`。`KernelStepHost` 要求宿主给出 `ModelStep` 实现。
- 宏调用其他宏（宏的层级封装）尚未实现；步骤种类里没有 `macro`。
- 风险分级由定义作者声明，内核不识别动作语义；`data_scope` 由宿主执行。
- 没有持久化：注册表与授权只在进程内。

## 10. 宿主接线（`macros/step_host.rs`）

T-RESTORE-A 实现了独立的宏步骤执行器：程序步骤、信号步骤直接走内核，效果步骤、模型步骤、目标解析走三个小接口。统一宿主 W3 已接入宏到模型意图和 Ring 2 绑定（第 11 节），直接宏目标见第 12 节。

### 10.1 组成

| 类型 | 作用 |
|---|---|
| `KernelCell<'k>` | 执行器工作期间借出的那一个 `&mut Kernel`。调度器要内核的只读权限视图（`Authority`），执行器要写内核（`call` / `signal_with`），同一个内核不能同时借出两种借用，所以经由它转借：`with`（独占）、`read`（共享），并实现 `Authority`。锁只在闭包内持有，调用三个接口时绝不持锁。**不可重入**：内核已借出时再借立即返回 `Err(Lent)`，不会等待 |
| `StepExecutor<E, M, R>` | 两次内核借用之间保留的东西：调用轮次的 twin、该版本的定义、名字目录、三个接口、调用者剩余预算与数据范围、路由与准入策略、在途票据、没人取走的轮次 |
| `KernelStepHost<'k, 's, E, M, R>` | `StepExecutor` 绑到一个 `KernelCell` 之后的 `StepHost`，由 `StepExecutor::bind` 返回。**所有步骤都在调度器交接的当场提交**，不留到下一拍 |
| `Directory` | 宏里用的名字 → 实例句柄：程序函数 `(program, function)`、信号路由 `route` |
| `Outbound` | 内核为宏步骤起出的轮次（调用或信号），由宿主运行；带该步骤的取消令牌 |

`Outbound` 里的 `Turn` 必须由宿主分发、finish 或 fail。没人取走的轮次**留在执行器里等**，执行器不会替宿主 `fail` 它，也不会因此把步骤变成 `Uncertain`；`KernelStepHost` 丢弃时什么也不做。调用结束、丢弃执行器之前必须 `StepExecutor::into_outbound()`：还有轮次时它返回 `Err(Undispatched)`，把轮次交还宿主去分发或显式 `fail`（此时执行器已消失，调用轮次的回执通道已关闭）。

### 10.2 三个接口

```rust
pub trait EffectSink {
    type Ticket: Clone + Debug;
    fn submit(&mut self, caller: &Turn, op: &str, target: Option<&ResolvedTarget>, args: &Value,
              scope: &DataScope, cancel: &Token) -> Result<(Self::Ticket, DataScope), StepError>;
    fn poll(&mut self, ticket: &Self::Ticket) -> EffectOutcome;
}
pub enum EffectOutcome { Applied(Value), Rejected(String), Uncertain, Pending }

pub struct ModelBudget { pub rounds: u32, pub wall_us: u64 }
pub struct ModelOutcome { pub value: Value }
pub trait ModelStep {
    fn run(&mut self, caller: &Turn, prompt: &Value, effort: Effort, tools: &[String],
           inputs: &[Value], scope: &DataScope, budget: ModelBudget) -> Result<ModelOutcome, StepError>;
}

pub trait TargetResolver {
    fn resolve(&mut self, caller: &Turn, op: &str, query: &Value, scope: &DataScope)
        -> Result<Option<ResolvedTarget>, StepError>;
}

pub fn intersect_scope(declared: &DataScope, caller: &DataScope) -> DataScope;
pub fn scope_within(scope: &DataScope, limit: &DataScope) -> bool;
```

| 接口 | 实现方负责 | 执行器保证 |
|---|---|---|
| `EffectSink` | 安全裁决、时效、最终验证、设备回执；**先裁决、后动作**；按 `cancel` 了结在途效果 | 权限交集；有效数据范围；同一效果只提交一次；`Uncertain` 不重放；回执原样交给调度器 |
| `ModelStep` | 跑一轮模型（含步骤声明的工具子集），返回符合声明输出类型的值；不越出给定的数据范围 | 工具集 = 该步骤声明的子集且不含 `tg`；预算为剩余且取小，为 0 则拒绝 |
| `TargetResolver` | 对象编号按当前候选、追踪引用按 T-K1、集合按 T-K2 的任务键与租约解析；只用本轮候选 | 解析失败使步骤失败；`Ok(None)` 也算失败；执行器不缓存、不重试、不回退 |

- `submit` 比任务书多一个 `cancel` 参数（调用令牌），`run` 多一个 `scope`（数据范围），`submit` 的返回值多一个"实际使用的数据范围"：没有它们，实现方无从知道取消，也无从执行数据范围，更没有可校验的求交结果。
- 三个接口都有 `&mut T` 的转发实现，宿主可以直接传 `&mut bridge`。
- `Token` 是 `macros::Token`（`programs::Cancellation` 的别名）；宏系统只在 `macros/cancel.rs` 直接依赖它。

### 10.3 权限交集与数据范围

一个步骤通过执行器的 `commit` 才离开执行器：

1. 调用令牌未取消；
2. `request.rights ⊆ def.required_rights`（宏声明范围）；
3. 调用者实例仍然存在，并且**此刻**仍持有 `request.rights`（`Kernel::permits` 实时读）。

效果步骤再查动作、资源、高风险是否落在 `def.effects` 内。交给 `EffectSink` 的权限就是 `request.rights`，一位都不加。调度器（`run.rs`）在每步开始前和效果提交点已经查过同样的两条，执行器是提交点上第二次、独立的复查。

**数据范围是宿主必须落实的责任，执行器提供闸门。** 交给三个接口的 `scope` 不是宏的原始范围，而是**有效范围**：

- 宿主用 `caller_scope` 声明调用轮次自己的数据范围时，执行器自己求交（`intersect_scope`：服务与来源取白名单交集，任一方禁止的来源保持禁止，只读任一方要求即只读，字节上限取小），三个接口拿到的是"宏 ∩ 调用者"。
- 宿主没有声明时，执行器只能原样转交宏的范围，**这时实现方必须自己与调用者的范围求交**——执行器无法代做，漏掉就是数据越界。
- `EffectSink::submit` 必须返回它实际使用的数据范围；执行器用 `scope_within` 校验，比有效范围更宽的答复使步骤失败（`Rejected`）。实现方要先裁决、后动作：越界的答复出现时，副作用必须还没有发生。
- `ModelStep` 与 `TargetResolver` 拿到的同样是有效范围，它们必须守在里面；这两个接口没有返回范围的通道，执行器只能信任。

### 10.4 取消、失败与不重放

| 事件 | 执行器的行为 |
|---|---|
| 调用轮次取消 / 授权撤销 / 版本退役 | 调度器在下一步前结束调用；执行器在提交前再查令牌，取消后不再向内核或接口提交任何东西 |
| 已交给 `EffectSink` 的效果 | 令牌随 `submit` 交给实现方，由实现方按取消处理；执行器不撤回、不重提，继续 `poll` 把迟到的结果记在案 |
| 已由 `Kernel::call` 起出的调用轮次 | `Outbound` 带调用令牌；`poll` 发现令牌取消时取消该轮次自己的取消令牌（内核会丢弃排队中的轮次），答复记为 `Uncertain` |
| 已交给宿主的 `Outbound` | 宿主据 `Outbound::cancellation` 自行处理：未分发的轮次用 `cancel_round()` 取消 |
| `EffectOutcome::Uncertain` | 报告一次 `StepError::Uncertain`，步骤失败，永不重提 |
| `EffectOutcome::Rejected(reason)` | 步骤失败，后继跳过 |
| 同一 `(invocation, ticket)` 再次提交 | 拒绝，设备收不到第二次（调度器本身也只交一次，这是执行器自己的闸） |
| 信号步骤声明了非 `Bool` 的输出 | 发送前拒绝：信号只回答"是否送达"，别的类型只能在发出之后变成类型错误 |
| 调度器已回收或已结算的票据 | `poll` 丢弃结果，不改变已交付的结局 |

### 10.5 驱动循环

```rust
let mut steps = StepExecutor::new(&turn, def, sink, model, resolver) // def: Arc<MacroDef>，来自 runner.get(id, version)
    .with_directory(directory)      // 程序函数与信号路由的名字
    .caller_budget(budget)          // 调用者剩余的模型预算
    .caller_scope(scope)            // 调用者自己的数据范围
    .allow_routes(|from, to| ...)   // 可选：宿主的路由 ACL
    .admit_rounds(|| ...);          // 可选：信号起轮时的准入
let cell = KernelCell::new(kernel); // kernel: &mut Kernel
let mut host = steps.bind(cell.clone());

let started = host.advance(&mut runner, id, now)?;  // 启动就绪步骤
for round in host.take_outbound() { /* 调用 → 程序队列并回执；信号 → dispatch_turn */ }
let progress = host.poll(&mut runner, now);         // 回执与答复 → settle，可能起出后继轮次
for round in host.take_outbound() { /* 同上：结算起出的轮次 */ }
// ……调用结束：
steps.into_outbound()?;                             // 还有没人取走的轮次时返回 Err(Undispatched)
```

- **`poll` 之后也要取轮次**：结算前一步会启动后继步骤。漏取不会丢：轮次留在执行器里，下一拍 `take_outbound` 仍会拿到；但调用结束时必须 `into_outbound()` 报出来。
- `advance` / `poll` 注入时间。直接调用 `runner.advance(&host.authority(), &mut host, id, now)` 时必须先 `host.at(now)`，否则内核调用会拿到旧时间。
- `poll` 在每个宿主节拍、或收到设备回执时调用；同一票据在离开 `Pending` 之前可以反复 `poll`。
- 执行器可以在多次内核借用之间长期持有，每拍 `bind` 一次即可；一次调用结束后用 `forget(id)` 清掉该调用的记账。
- **内核已借出时宿主不得再经 `KernelCell` 访问内核**：`advance` 与 `poll` 期间内核可能正被借给内核调用。`allow_routes` 与 `admit_rounds` 是在内核调用内部被调用的，它们再借只会得到 `Err(Lent)`（步骤因此失败），不会死锁。

### 10.6 集成线要实现什么

| 接线 | 建议落点 | 要点 |
|---|---|---|
| `EffectSink` | `host/device_bridge.rs` | `submit` 先裁决、后动作，返回票据与实际使用的数据范围；`poll` 读设备回执（`Applied` 带回执值）；安全裁决、时效、最终验证都在这里；按 `cancel` 了结在途效果 |
| 调用者的数据范围 | 宿主自己的 ACL | 用 `caller_scope` 交给执行器求交；给不出时，实现方必须自己求交 |
| `ModelStep` | 直接 `StepExecutor` 调用者的模型接口（正式 Host 不走这里，走 `MacroStepHost` 的 `pending_models`，见第 11 节） | `run` 在调度器调用内同步返回；工具集已剔除 `tg`；预算为剩余且取小 |
| `TargetResolver` | `targets.rs`、`tracking.rs` | 对象编号按当前候选；追踪引用按 T-K1；集合按 T-K2 的任务键与租约；空集合、消失的对象、失效的引用都让步骤失败 |
| 程序与信号路由 | `host/program.rs`、`host/macro_host.rs` | 宿主按十进制程序编号与函数名匹配唯一可按句柄调用的 Trigger。调用保留步骤权限、作用域和内核准入检查。信号按 route 解析，并核对调用者对目标的信号授权。 |
| 模型意图 `Macro { id, args }` | `host/intent.rs`、`host/parser.rs`、`host/intents.rs` | `runner.invoke(&turn, id, version, args, now)`；`args: Vec<Value>` 要适配成定义声明的具名参数对象；`runner.list_visible(Some(&turn))` 给出可调用的版本 |
| 模型意图 `Define { target, code, steps }` | 同上 | 旧浏览器宿主的宏定义形状（`browser.rs` 的 `define`）；新系统的定义是完整 JSON，需要翻译或新增意图；Ring 2 不能发布 |
| `macro_selector` 轮次的工具列表 | Ring 2 Functions 选择器档（§11） | 只给单个 `run` 工具，枚举=允许清单∩live use grant 的版本钉死 op；不列 `tg` 或其他工具 |
| Trigger 的宏目标 | `triggers.rs`、`host/macro_host.rs` | 已支持：`Target::Macro { id, version }`，正式 Host 配置与调度见第 12 节 |
| 出站轮次 | `host/mod.rs` | `OutboundKind::Call` → 入程序队列、运行、`reply`、`finish`；`OutboundKind::Signal` → `dispatch_turn`；令牌取消时 `cancel_round()` |
| 撤权 | `host/**` 的 tg 处理 | `Kernel::revoke` 收窄调用者权限后，下一步在调度器与执行器两处都被拒 |

### 10.7 限制

- `ModelStep::run` 是直接 `StepExecutor` / `KernelStepHost` 的同步契约：使用这个接口的调用者自己保证不长时间占用内核线程。正式 `Host` 的宏执行（`host/macro_host.rs` 的 `MacroStepHost`）不经过 `KernelStepHost::model`：模型步骤以 `MacroInvocation.pending_models` 状态保存，由 `macro_host::pump` 每拍按每个待决模型流的上限用 `Receiver::try_recv` 有界排空并 `runner.settle`，`Host::step` / `pump` 不再同步等模型。
- 信号步骤的输出类型只在执行时把关（只允许 `Bool` 或不声明）；发布时拒绝需要改 `macros/validate.rs`，不在本任务。
- 模型步骤的剩余预算按执行器自己的计数与调度器记录的起始时刻折算；不经 `host.advance` / `host.poll` 驱动时只知道总量。
- 程序步骤的数据范围传不过去：`Kernel::call` 没有 `data_scope` 参数，只能由程序侧自行裁决。
- 执行器持有调用轮次的一个 twin（`Turn::twin`），只用它发起调用和信号，从不完成它。
- 路由 ACL 与轮次准入默认放行；名字目录由宿主提供，句柄换代后由内核拒绝。
- 一个执行器服务一个版本的定义；`submitted` 等记账按调用保留，长期复用时用 `forget` 清理。
- 宏不能调用宏；`Target::Macro` 是直接目标的槽位形态，不是可嵌套调用的步骤形态（第 12 节）；注册表与授权只在进程内。

## 11. 宿主接线现状（W3）

`kernel/src/host/macro_host.rs` 已把 T-MAC1 的注册表、版本化授权与调用器接到统一宿主。

宏步骤的 `hold_key`、`key_down` 和 `hold_button` 由发起调用的轮次负责清理。直接宏目标使用自己的 Trigger 轮，模型调用宏时使用调用方的模型轮。跨步骤按住的输入会保留到显式抬起成功或该轮结束。设备拒绝按下时无需清理，结果不确定时按可能已经按下处理。清理回执记在所属轮的 `input.released` 或 `input.release_failed` 中，宏的效果账本仍按原动作及设备回执计数。

- **入口**：Ring 1（或 Ring 0）的模型输出 `define`。旧形状 `{"target":"T2","code":"A","steps":[...]}` 会翻译成版本化宏 `id="T2.A"`，`version` 按已有版本递增；富形状 `{"macro":<MacroDef>,"bind":{"target":"T2","code":"A"},"grant":["T2"]}` 直接发布完整定义。无 `steps` 的旧形状收回字符绑定并退役所绑版本。Ring 2 的 `define` 被注册表按 Ring 方向拒绝且不落记录。
- **旧式步骤依赖（T6）**：旧形状的每个步骤是 `{"<op>":{...},"after"?:[...]}`。`after` 沿用显式依赖语义：整数是 0 起步骤下标，字符串是 `sN` 步骤 id；`legacy_def` 把引用原样映射为宏步骤 `after`，不再全部置空。被依赖步骤必须成功（`effect` 收到应用回执、`program` 收到回复、`signal` 投递成功）；失败或未知结果让后继跳过并使宏返回失败，撤权/退役取消未开始步骤，自引用/环在发布时以 `StepCycle` 拒绝，未知引用在翻译时拒绝且不发布/不授权/不绑定。无 `after` 的步骤保持无依赖并可并行，返回步骤仍统计全部步骤。`signal` 成功只表示已投递，需下游结果时用 `program` 调用等回执或完整宏。旧式步骤里除 `after` 外的额外字段（`id`/`output`/`branch` 等）、`wait`、`any`/`track` 等不可表达的简写明确拒绝并提示改用完整宏；解析器只把“单个受支持操作 + 可选 `after`”的旧式步骤规范化，其余旧式步骤形状（额外同级字段、多个操作、非对象等）原样转交宿主 `legacy_def`，由调用轮的 `intent.refused` 给出清晰原因并保持零发布/零授权/零绑定/零动作，不再以通用 malformed-command 中止模型流。`define` 工具描述同步给出语法。
- **发布者权限与禁止扩权**：发布前检查发布者（Ring 0 批准者同样是发布者）当前内核权限必须覆盖 `MacroDef.required_rights`（编译期保证它是全部步骤实际执行权限的并集：effect 含动作所需位；signal 含 `signal`；model 含 `inference`；program **同时**要求 `run` + `signal`，因为调用程序等于向程序 Trigger 发信号、`MacroStepHost::program` 会同时校验调用者的 `SIGNAL`）。缺少任一权限（例如无 `HID` 的 Ring 1 发布 click 宏，或无 `SIGNAL` 的 Ring 1 仅持 `RUN` 发布 program 宏）即通过调用轮次的 `intent.refused` 拒绝，不发布、不授权、不落字符绑定。Ring 2 不能发布宏。
- **宿主风险策略与批准撤销**：`fill`/`type`/`fill_at`/`press`/`key_down`/`key_up`/`hold_key`/`hold_button`/`button_up`/`drag`/`announce`/`speak`/`any`/`track` 即使作者写 `high_risk:false` 也被升级为高风险；范围不允许时发布校验拒绝，允许时还须发布者已由宿主 `set_approver` 批准（只有 Ring 0 可成为批准者）。`set_approver(principal, false)` 撤销该批准：此批准者已发布的高风险版本立即不可再被新调用（`ApprovalRevoked`），在途调用取消未提交步骤，已派发效果保留一次回执且不重放，菜单不再广告该版本；重新加入名单不复活旧版本，只影响新版本发布。
- **字符绑定与冲突事务**：`define` 的 `bind` 把 ASCII 字母/数字绑定到目标 Symbols LLM Trigger 的配方 `Offer::SymbolMacro`；`bind` 自动为目标授予钉死版本的 `use` 权限（`grant` 中重复列出不重复授予）。发布前用 `Kernel::validate_symbol_macro_offers` 检查静态符号和已有动态绑定是否同码冲突：冲突在发布时拒绝（如 `DuplicateSymbol`），不写注册表/授权/绑定，旧配方保持不变可继续使用；`set_symbol_macro_offers` 只在完整校验通过后一次性替换，失败不破坏原 recipe。配方以快照随轮次冻结：在途旧轮次继续使用旧版本定义，新轮次使用新绑定；新版本不继承旧授权。菜单只广告仍有有效批准且该 Trigger 持有 live `use` grant 的绑定；legacy 菜单标签为 `A=T2.A`（不重复 `A=A=`）。
- **数据范围（D3）**：每个步骤执行前按有效范围检查：宏声明的 `data_scope` 与宿主通过 `Host::set_caller_scope(handle, Some(scope))` 安装的调用者 ACL 求交（白名单按字段取交集；任一方非空的禁止来源保持禁止；只读任一方为真即只读；`max_bytes` 取小；无宿主 caller scope 时使用宏自身范围）。`effect`/`program`/`signal`/`model` 均先检查场景 origin（`denied_origins` 与 `origins` 白名单；无观察 origin 且要求白名单时拒绝）、`read_only`（仅 effect 的 `capture` 视为读）、`services` 白名单与 `max_bytes`；范围不允许时步骤在产生任何内核调用/信号/模型请求/设备动作之前拒绝。`services` 非空时：effect 需全部 resources（或空 resources 时的 op）在白名单；program 需程序名/编号/函数之一在白名单；signal 需路由或 payload.service 在白名单；model 需模型名/provider/`llm`/`model` 之一在白名单。`max_bytes` 是单次调用累计的出站序列化字节上限（请求、输入、工具与参数），超出即拒绝且不再发送。
- **步骤执行**：程序步骤走 `Kernel::call` 并把子轮次交给宿主；信号步骤走 `kernel.signal_with`/`signal_named_with` 并设置调用授权；设备效果步骤调用 `Kernel::macro_effect` 建立独立本地内核效果流，复用权限、资源串行、最终验证与回执。每次步骤开始前按 `Authority` 快照复查调用者存活与权限，取消令牌覆盖授权撤销、批准撤销、版本退役与急停。
- 当宏仅等待已打开的模型流时，Host 取各流的绝对截止时间与其他定时器的最小值。新事件和最后一个发送端关闭都会唤醒 Host。队列尚未排空、撤权、撤回审批或还有可运行步骤时，仍安排下一拍。共享请求池已满时，取最早额度返还时间与宏截止时间的较早者，临时提额后重新判断。只有预留量预测阻止准入时，以及等待设备或程序时，保留原调度方式。
- **宏模型步骤非阻塞调度**：`MacroStepHost::model` 在核对预算、权限与数据范围后只把请求提交为 `MacroInvocation.pending_models`（`Submission::Accepted`），不在 `Host::step` / `macro_host::pump` 的调用栈里等待模型。`pump` 每拍用 `EventSink` + `Receiver::try_recv` 非阻塞排空（**每个待决模型流每拍**最多 `MODEL_EVENTS_PER_PASS=256` 个事件，读满后该流剩余事件留到下一拍；单宏单拍上界=该宏待决模型流数×256，多宏相加；`Host::step` 可含多个 pump 拍，单次 step 总排空量按拍数相乘，仍按事件数有限、不等待）；只有 `Completed` 才以 `runner.settle(Ok(text))` 结算，`Failed` / 通道断开结算 `StepError::Failed`，`Cancelled` 结算 `Uncertain`。**绝对期限**：接单时一次算出 `deadline_us = macro.invoked.started_us + max_wall_ms*1000`（`macro.model.request.deadline_us` 可观察），文本增量、空增量、推理增量都不重置；`runner.advance` 在 `now >= deadline_us` 决定 `Failed(Timeout)`，宿主同时取消 transport `CancelToken`、释放准入并丢弃接收端，迟到事件不会重入或重复结算。调用者失联或撤掉 `INFERENCE` 在下一拍取消 transport 并结算 `Rejected`（宏失败）；授权撤销、版本退役、批准撤销、急停与调用轮取消经取消令牌或 `cancel_ids` 立即取消 transport 并释放准入。`Host::macro_model_requests` 只在请求真正发送时 +1（与调用轮计数分开）；`Completed{usage}` 的 provider 原始 usage 记入 `macro.step` 的 finished 条目与 `macro.finished.steps[].usage`（没有回执则缺省）。**准入口径**：`Kernel::try_acquire_model_lease` 复用同一 `Admission` 账本的单分钟池与 `charged` 计数（普通/语音/提额归属沿用调用者 Trigger；普通池同样过 `project` 检查），额度不足时停在待准入状态、下一拍重试，不阻塞也不提前失败；**并发槽按模型轮计数，宏子请求归属已获准入的调用轮，不占第二个并发槽**（否则 `concurrency=1` 时调用轮持有唯一槽又等待自己的子请求，必然超时）；待准入重试不写 `admission.wait`/`admission.denied` 事件（内部等待，受绝对期限约束），与普通模型轮的拒绝事件口径不同。
- **撤权与设备回执。** 撤销授权或退役版本会取消在途调用。宏失败、超时或取消时，宿主撤回仍在内核排队的效果，并按票据请求设备撤回尚未开始的 `act`。已经派发的动作都等设备回执。成功撤回按设备拒绝记账，已经开始的动作按实际结果记账，均不重放。宿主急停在 `Host::estop` 中取消全部宏调用并撤销未开始的本地效果流。
- **同一调用的后续动作。** 有待结算的宏效果时，模型轮把派发留给本次宿主驱动中宏运行器之后的提交阶段。同一次派发中，某步被拒绝后，内核暂缓该调用中仍在排队的动作，等运行器决定调用结果。即使同一模型轮发起多个宏，其他调用仍可竞争空出的资源。
- **排空范围、超时与迟到成功（T8 followup 口径）**：`macro.finished` 只等宿主仍持有的已接受设备效果全部收到终态；不等待未回复的 `program` 子调用或 `signal` 接收者。墙预算到期时运行器先确定 `Failed(Timeout)`（`outcome_us`），仍在设备在途的效果保留归因，迟到回执更新 `device_end_us` 后才发 `macro.finished`。撤权/退役/急停取消（`Cancelled(GrantRevoked/Host/...)`）后到达的设备成功回执只把 `device_end_us` 推进并在 `steps[]` 记录该步骤实际 Done，**不把 outcome 改回 Returned，也不重放/复活调用**；若取消时尚无设备效果在途则直接以 `Cancelled` 结束。超时/取消时仍未回复的程序子轮继续独立运行并保留 `origin/root_round/parent_round/invocation/step/via` 归因，宏已按 Timeout/Cancelled 交付终态，不因孤儿程序工作而挂起或改判（孤儿工作本身是已知边界）。
- **效果终态与计数（D4，已与 W0 final 集成）**：稳定 `effect_id`（不随流重开复用）、按排队 id 的设备桥事件、每个效果恰好一个终态及未到桥的跳过/拒绝/取消/条件失败补发 `effect.rejected`，均沿用 W0 final 的单一实现（`host/round.rs`、`host/device_bridge.rs`、`host/llm.rs` 的终态上报不重复分配、不重复发事件）；W3 宿主只保留 skipped-dependency 原因文本与 `round.committed.effects = ledger.dispatched` 语义（只统计实际进入设备桥/输出路径的提交，不把被内核跳过或拒绝的排队效果计入）。W0 相关测试已按该计数字段对齐：失败依赖与撤权队列各有单终态，`round.committed.effects` 为实际派发数。`docs/CONFIG.md` 与 `docs/HOST-LLM.md` 的宿主接线说明同属本实现。
- **模型菜单可见性（R1-a）**：正式 `Host` 启动即启用已安装宏处理器的 `define` 与 `macro` 能力（`Host::enable_core_tools`）。每次请求按 Trigger 的 Ring、协议与当前授权生成工具表：只有 Functions 协议下发函数工具（Compact/Symbols 是文本协议，不再携带 `tool_choice: "none"` 的无用函数目录）；`define` 只给 Ring 0/Ring 1（Ring 2 永不显示），Ring 1 缺某项 rights 时仍可看见 `define`，发布时再由发布者权限检查给出 `intent.refused`；`macro` 只有该 Trigger 持有可用 live `use` grant（对应版本仍 published、未退役、未撤销批准，且符合自身 `output.macros` allowlist）时才出现。工具表由 `assembly::core_tool_names_for` / `allowed_core_names` 计算，`core_allowed` 只过滤前缀中的不可变目录；`macro_host::refresh_all` 在每轮组装前同步授权变化。`define` 的 schema 在描述中给出可复制的最小合法 legacy 形（`DEFINE_LEGACY_EXAMPLE`：`{"target":"T2","code":"A","steps":[{"click":{"x":10,"y":20}}]}`）与 rich 形（`DEFINE_RICH_EXAMPLE`：`macro` + `bind` + `grant`）；历史轮次里旧工具定义不因出现在前缀而重新生效。
- **Ring 2 宏选择器（`execution: "macro_selector"`）**：独立于既有 Symbols `macro_only` 档的显式选择器档，仅 `ring=reactor`、`target.kind=llm`、`inference.protocol=functions`，且同样 fail-closed：`input.tools.core=false`、`input.tools.tail=[]`、无启用的 `tools` 输入块、`output.free_text=false`、`output.macros` 非空允许清单。注册时由 `set_macro_only` 锁入同一纯宏策略（后续 `tg set` 不能加回工具目录、tail、tg 或改写协议），同时由 `set_macro_selector_ops` 写入选择器操作表。每次新轮组装前 `macro_host::refresh_selector` 从当前 `output.macros` ∩ 该 Trigger 的 **live `use` grant** 求操作表：每个允许清单 id 只取最新的未退役、未撤销批准且持有 live `use` 的版本，op 为版本钉死的 `id@version`（最多 64 项）；无可执行授权时菜单为空且不退回其他工具。选择器轮的模型请求只带一个 `run` 工具：`{"name":"run","parameters":{"properties":{"op":{"enum":["id@version",...]}}}}`，没有 `tg`、没有其他函数/动作/自由文本菜单。宿主解析器把 `run {"op":s}` 转成 `Macro { id: s, args: [] }`；`macro_host::invoke` 先要求 `raw_id` 命中本轮快照的 op（版本钉死，伪造/未列出版本、不带版本的 id、允许清单外宏均 `intent.refused`），再走既有版本解析、轮配置+当前 `output.macros` 允许清单、`MacroRunner::invoke` 的 live `use` grant/版本退役/批准撤销/lifetime/参数检查与全部步骤执行、预算、权限交集、取消令牌、归因事件和回执。轮快照发出后撤销 `use` grant：下一轮菜单立即移除该 op；在途快照的调用在 `MacroRunner::invoke` 被 live grant 复查拒绝（`intent.refused`），已启动宏的撤销取消沿用同一 runner/`cancel_ids` 路径且不重放。`kernel/src/executor.rs` 的实验 `register_executor`/`run_macro` 不是本档路径、行为未改。**Host 意图入口白名单（F2 安全复核后续）**：锁定为 `macro_only`∩`Functions` 的 selector 轮在 `intents::dispatch` 最前处只放行 `run` 产出的 `Macro` 与 `Completed` 自己封口的无 `call_id` 协议结束标记 `End`。其余任何工具产生的意图——设备动作（click/dblclick/move/fill/speak/display/announce/capture 等）、signal/call/reply、tg 管理、`edit`/`sql`、view/trace、define/text/wait/renew 以及带 `call_id` 的伪造 `end`——都在进入具体处理器及授权/SQL/归档检查前被 `round.refuse` 明确拒绝：该意图封为 `Sealed::Other`，产生一条带 `op`/`reason` 的 `intent.refused` 和一个错误 `function_call_output` 回执，不调用对应处理器，不改变归档节点、`edit_index`、设备或宏调用状态；轮次只能提交自身空生命周期（`effects:0`）。因此即使归档已接线、内核/归档 Read+Edit 授权齐备，伪造 `edit`/`sql` 也不再静默 noop。判据来自轮次启动时不可改写的 recipe，而非可编辑模型配置；普通档、旧 Symbols `macro_only`、解析器与实验 executor 均不变。
- **事件**：`macro.published`、`macro.granted`、`macro.invoked`、`macro.step`、`macro.model.request`、`macro.finished`、`macro.withdrawn`；直接宏目标在调用前被拒时发 `macro.refused`（第 12 节）。模型路径的拒绝通过调用轮次的 `intent.refused` 报告（发布无权/绑定冲突/无效范围等均为明确 reason）。
- **菜单刷新时序（F1）**：`Host::deliver`、`Host::dispatch`、`Host::step`（调度器取轮次前）与 `Host::drive` 都先调用 `macro_host::refresh_all`，且 `llm::start` 在组装请求前再次刷新并把当前有效 `SymbolMacro` 块同步到新轮次自己的 recipe 快照（只改尚未启动的新轮次，不触碰已启动的在途轮次）。同一时点还会把 slot recipe 当前的 `core_allowed` 复制到该未开始/重试的 turn（例如因归档 writer 未就绪被 `defer_archive_round` 的 SQL 读轮，在等待期间撤销或新授 use grant，重试的新请求按最新 grant 显示/隐藏 `macro`；已开始轮次仍保留自己的旧快照）。因此撤销 use grant 或批准后即使不先调用 `host.step` 而直接 `Host::deliver`/`dispatch` 启动新轮，请求菜单也不会广告失效字符。

- **静态符号前置（D1）**：`HostConfig.symbols` 的 `action` 除形状校验外必须能由宿主 `effect_of_action` 表达为效果；当前无映射的 `Action::Drag`/`DragObject`/`ButtonUp` 在配置语义校验（`symbols[i].action`）和 `Host::register`（`BindError::UnsupportedAction(name)`）都前置于任何模型请求被拒绝，不再注册成功后到字符到达才失败。
- **限制**：`target.kind=macro` 的 Trigger 已支持直接调度同一个 `MacroRunner`（第 12 节）；`macro_only` 保持 Symbols 绑定字符（未改语义）；另设 `execution: "macro_selector"` 的 Ring 2 Functions 选择器档已由正式 Host 接线（见第 11 节）；宏模型子步骤不再阻塞宿主节拍，但每个待决模型流每拍只排空 256 个事件（单宏单拍上界=该宏待决模型流数×256，多宏相加；一次 `Host::step` 可含多个 pump 拍，总排空量按拍数相乘；仍按事件数有限且不等待），该流余量留在 transport 接收队列（`EventSink` 本身仍是无界生产者队列）；**PHASE53/Round121 接收端载荷上限**在宏宿主排空事件时硬执行：单事件载荷 `macro_host::MODEL_EVENT_MAX_BYTES=1MiB`（UTF-8字节；TextDelta/ReasoningDelta、FunctionArgsDelta的call_id+delta、FunctionArgsDone的call_id+name+arguments、Failed.error、ItemAdded/ItemDone JSON、Other event+data JSON、Completed.usage JSON 全覆盖；Cancelled/无usage Completed为0），单子模型调用累计非终态载荷 `macro_host::MODEL_CALL_PAYLOAD_MAX_BYTES=8MiB`（text/reasoning/tool arguments/items/other 均计字节，multibyte按实际UTF-8字节；终态 usage/error只过单事件检查，不计入累计文本）。任一超限会**立即以 `StepError::Failed` 固定 detail 失败**（`...exceeded the per-event payload byte limit (1048576 bytes)`、`...exceeded the cumulative payload byte limit (8388608 bytes)` 或下述 host-wide budget detail），清空/丢弃已收集 prefix、取消 transport token、释放 lease、丢接收端；不静默截断、不把partial文本作为 Completed 成功，不提交/派发依赖该结果的后续步骤，`macro.finished` 为 failed 可观察。其它 pending_models/调用独立，仍每拍每流最多256事件、不阻塞不等待、原有 wake/backlog/期限行为不变；已收到但尚未排空的后续事件随接收端丢弃不会重入。**PHASE123/Round123 全局accepted payload预算（补N×8MiB残余）**：一个 Host 内所有并发 pending macro model child calls（跨 invocation/stream）共享 `macro_host::MODEL_GLOBAL_PAYLOAD_MAX_BYTES=12MiB(12582912 bytes)`。选取12MiB = 单call上限8MiB + 4MiB并发peer headroom：单个noisy call最多耗8MiB，不能吞掉整池让无关call全部饥饿；例如两call各<8MiB但合计超过12MiB会真实触发共享预算（32MiB则两个各自<8MiB的call不可能跨池，无法满足并发冲突测试）。事件被接受前在同一次单线程poll内原子预留该非终态payload字节（与per-call `payload_bytes`同一计费口径；终态usage/error只过per-event不计）；若 `reserved+event_bytes >12MiB`，**只拒/失败该越界call**：固定 `StepError::Failed` detail `the model step response exceeded the host-wide macro model payload budget (12582912 bytes)`，清空其partial text、取消token、drop receiver，经 `dispose_pending_model` 释放它自己此前全部reservation；其它pending calls的reservation保留、正常继续完成，不因 offender 失败/释放被取消或重试。取消/超时/estop/提前结束清理路径同样释放各call reservation（成功Completed也释放）；无泄漏，之后新call可重新使用全池。精确等池上限的已接受bytes仍合法；不静默截断、不partial Completed/commit/retry。**范围诚实**：预算是**每个Host实例的MacroRunner/pending_models作用域**，经Host内字段记账，不是进程全局static、不跨Host/不持久化；宏子模型流的transport EventSink排队另有PHASE124上游非阻塞有界（见下）；普通LLM rounds自PHASE125起也改为非阻塞有界队列（见 docs/HOST-LLM.md），不再是legacy无界；终态usage/error up-to-per-event不计共享池；不声称阻塞producer backpressure或跨进程aggregate。自G-Integration-4起normal/macro两池同时记入per-Host `HostAcceptedPayloadBudget`总账本，总界24MiB（=12+12，默认不先命中，子池/旧detail不变）；预算拒绝的`macro.finished`带additive `payload_budget:{scope,limit_bytes}`，详见 docs/HOST-LLM.md。 **PHASE124/Round124 上游有界队列（宏子模型流专用，尽力而为不阻塞）**：宏子模型流改用 opt-in `EventSink::new_bounded`（`sync_channel` + **只 `try_send`，永不阻塞 Host/发送方**）；普通 LLM rounds不再用旧`new()`无界语义：自PHASE125起它们改用各自非阻塞有界队列（`EventSink::new_bounded`，见 docs/HOST-LLM.md）。每stream内置：最多`macro_host::MODEL_EVENT_QUEUE_CAPACITY=4096`个排队事件；单event上游payload<=`MODEL_EVENT_QUEUE_MAX_EVENT_BYTES=8MiB`（故意大于下游per-event1MiB，使现有1MiB+1 oversize仍进入队列由下游给出原typed per-event失败；>8MiB才在send即拒）；排队payload字节和<=`MODEL_EVENT_QUEUE_MAX_BYTES=9MiB`（8MiB满per-call合法payload+1MiB终态usage/error余量，因此下游per-call允许的完整响应不会因正常排队字节被上游提前拒）。每stream原子计queued payload，Host `try_recv`收到时释放该event字节。任何上限越界：`send`立即返回false、永久取出/关闭sender（含已有clones后续send都false）、`overflowed=true/closed=true`、wake Host；**不等待/不阻塞/不静默截断**。内置HTTP `pump`对false结束`StreamEnd::Closed`，Scripted play返回并ack；Host先排空已接受prefix，最后`Disconnected`且overflowed→固定 `StepError::Failed` detail `the model transport event queue overflowed its bounded upstream capacity; the step response is incomplete`，取消token/drop receiver，不返回partial Completed/Value不retry；若下游per-call/epevent cap先触发则仍原typed fail（两者皆failclosed）。内置生产者忽略false也无silent success：sender已永久关闭且无后续terminal入队。**为何不选阻塞backpressure**：`ModelTransport::stream_into`公共trait可由调用线程同步send（测试门类/自定义embedder），Host在stream启动调用栈阻塞等队列腾位会自死锁；HTTP仅spawn失败同线程发Failed也需不阻塞。因此放弃阻塞send，采用非阻塞有界+overflow failclosed。**诚实边界**：上游有界的是发送端入enqueue的保留队列（payload bytes+event count）；单event已由transport生产/构造后才交给send，超大分配瞬时仍发生，不限制生产者CPU/已分配局部String，也不提供阻塞式end-to-end backpressure。只覆盖宏子模型流；普通LLM rounds自PHASE125起另有自己的非阻塞有界上游队列（docs/HOST-LLM.md），不再是legacy unbounded；每stream9MiB，非进程/跨stream总池（另见本节PHASE123每Host accepted 12MiB预算；两层独立计数并协同failclosed）。上限是当前宏子模型步骤内置常量，不是新配置字段/绕过开关；待准入的宏模型请求只按宿主拍重试（`next_wake_us` 对在途宏仍给 `now+1`），没有专门配额事件；准入并发不另计宏子请求、待准入重试不写 `admission.*`（见上条）；程序步骤的范围由宿主在 `Kernel::call` 前按有效范围核验，`Kernel::call` 自身不携带范围，程序内部继续访问的数据需程序侧自行约束。

## 12. 直接宏目标（task-19）

Trigger 的正式配置可以直接把一轮调度交给一个已发布的宏：`target.kind="macro"`，`target.macro={"id":<正整数>,"version":<null|正整数>}`（契约规则见 `docs/CONTRACT.md`）。它**不**强制先开一轮 LLM，也不创建模型轮次；只有宏定义声明的 model 步骤才会发出模型请求（计入 `Host::macro_model_requests`）。

### 12.1 标识、版本与授权

- **数字 id ↔ 宏字符串 id**：契约的 `target.macro.id` 是 `u64`，宏注册表的 `MacroDef.id` 是字符串。直接目标按**规范十进制字符串**映射：`id: 7` 调用注册表中 `id == "7"` 的宏（`n.to_string()`，无前导零、无符号）。用富 `define` 形状发布时写 `"macro":{"id":"7", ...}`。legacy `define` 自动生成的 `"T2.A"` 这类字符串 id 不能由数字直接目标寻址；需要直接目标时请发布规范十进制 id。只有正 id 有效；id 0 在配置校验阶段拒绝。
- **version = null**：每次发起时在**未退役**的版本中取最高版本（不是固定发布时版本，也不看调用次数）；若某个最新未退役版本随后被撤销授权或批准撤销，则选择它并**明确拒绝**（`macro.refused {version: 该版本}` / `round.aborted`），不会回退到更老的可用版本。全部版本退役时拒绝；没有发布过任何版本也拒绝。
- **version = 正整数**：钉死该版本，即使有更新版本也不跟。该版本不存在（包括超过 `u32::MAX` 的值）、已退役、无 live `use` grant、批准撤销、过期、超出 invocation 限额或绑定参数失败，均在启动时拒绝且不尝试其它版本。
- **配置准入**：宿主 `HostConfig::check` 接受 `target.kind="macro"`（不再以“注册表为空”拒绝）；`target.macro` 缺失或 id 0 由契约校验报错。宏注册表是动态宿主状态，配置登记不要求宏已发布：未发布在调度时明确拒绝。显式 `rights` 必须含 `run`（错误 `triggers[i].rights`）；缺省非 LLM 目标的权限集自动加 `run`。
- **两层权限**：内核 `Rights::RUN` 决定该 Trigger 是否能启动非模型轮；执行宏步骤时，调用者的**当前**内核权限必须覆盖步骤固有权限（click 需要 `hid`、program 需要 `run+signal`、signal 需要 `signal`、model 需要 `inference` 等，见第 10/11 节权限交集的既有实现），并须持有目标版本的 live `use` grant。普通做法是 Ring 1 的富 `define` 在 `grant` 列出直接目标编号（如 `["T2"]`），或由宿主 API 授予；直接目标不会自授权。Ring 0/宿主发布的高风险宏还须活的批准，批准撤销与 grant 撤销会取消在途调用。
- **参数**：契约直接目标没有 `args` 字段：调用固定以空对象 `{}` 适配参数。有必填参数且无默认值的宏在启动前被 `bind_args` 拒绝（`bad arguments: missing required parameter ...`）；可选项按默认值生效。

### 12.2 运行与观测

- **同一个执行器**：`Host::dispatch_turn` 对 `Target::Macro` 调用 `macro_host::start_direct`，由同一个 `MacroRunner` / 注册表 / 授权存储 / 批准门 / 预算 / `MacroStepHost` 驱动；`MacroInvocation.queued` 为 `None` 表示直接调度，`Some` 仍表示模型 `macro` 意图的回复。直接目标没有第二个调度器，不占用模型轮计数；program/signal/effect/model 步骤分别复用既有 `Kernel::call`、`signal_with`、`Kernel::macro_effect`（本地效果 lane 接受 `Target::Llm | Target::Macro` 的 owner）、`MacroStepHost::model`。
- **生命周期**：宏正常返回视为本轮静默完成，直接走内核既有的 `complete_config`：`auto` 保持运行并等下一次源事件；`explicit`（默认）进入 Grace，在下一调度拍以一轮 Grace 再执行一次宏，再静默则停止；`once` 或 `max_fires` 用尽按既有规则结束（一次性实例无需第二轮）。失败、取消与未知不当作静默，`fail_round` 以非提交结束；仍存活的实例可在下一次源事件重新开始新调用。`lifecycle.grace` 的确认轮沿用同一路径。
- **事件链**：直接调度有 `trigger.fired`、`round.started {target:"macro", version}`；成功开始调用后发 `macro.invoked {invocation,id,version,caller,args,direct:true,caller_round}`；步骤仍发 `macro.step` 和（若有）`macro.model.request`；终态发 `macro.finished {invocation,id,version,kind:"returned|failed|cancelled",value,outcome,direct:true,caller_round,counters,steps}`，随后成功是 `round.finished {outcome}`、失败/取消是 `round.aborted {reason}`。模型 `macro` 意图的 `macro.invoked` 使用同一约定：带 `direct:false` 与 `caller_round`（等于事件承载的 ModelRound id）；其 `macro.finished` 同样 `direct:false`/`caller_round`。启动前拒绝（未发布、错版本、退役、无 grant、批准撤销、缺参等）发 `macro.refused {id,numeric_id,version,requested_version,kind:"refused",round,reason,outcome?,direct:true}`，**不**发 `macro.invoked`/`macro.finished`，并发 `round.aborted`。`Host::last_macro_result(handle) -> Option<&Value>` 保存最近一次返回/失败/取消/拒绝的对象（与 `macro.finished` / `macro.refused` 的数据一致），挂接 Trigger/面板可直接观察而无需重放效果；并发调用时它只对应最后完成或最后被拒的那一次调用，不是合并视图。
- **失败与未知**：设备拒绝/失败/uncertain、步骤 Denied/Timeout、预算或权限失败使宏终态为 failed，直接轮 `round.aborted` 且原因含 `the direct macro failed`；`macro.finished.steps` 与 `outcome` 保留原因。设备桥的 `effect.uncertain` 照发；设备桥按**本地效果流**记录该流自身的终态是否为 unknown（`DeviceBridge::take_local_uncertain(stream)`），宏执行器在处理该 invocation 自己的 pending effect 时消费这个标记，并只写入该 invocation 的 `macro.finished`/`last_macro_result` 的 `uncertain: true`（该调用自身设备回执的归属标记；`kind` 按最终 outcome 为 `failed`，或在调用已取消并排空期间才收到自己 unknown 时为 `cancelled`）。标记不是 caller 级计数或基线差值：同一直接 Trigger 在 `max_inflight>1` 下并发调用，或同一 ModelRound 并发多个 macro intent 时，一个调用的 unknown 不会污染另一个成功 returned 的调用；`last_macro_result` 只保留最后完成/被拒那次的对象。不重放，下一次新调度是新调用。取消（grant/批准/RUN 撤销、急停、调用者取消、`MacroRunner::cancel`）使终态 cancelled，直接轮不得提交。取消收尾按效果流**是否已由设备桥派发给设备**区分，而不是以 `runner.is_settled` 判断：`DeviceBridge::has_pending_kernel_stream(stream)` 为真表示已派发、等待回执，保留并由设备桥 `track_local` 收一次（回执到达后释放调用者 in-flight 槽，unknown 不重放）；为假表示仍在 kernel local lane 排队（例如等 HID 资源），取消时必须立即 `abort_stream` 撤回该 Waiting 调用并由 `collect_local` 释放槽，不能交给 `track_local` 等待资源释放后派发。这样同 Trigger `max_inflight>1` 时撤权后第二条未派发 click/fill 不会在首条回执释放 hid 后被实际派发。
- **T8 排空与取消/未知（整合 main 后的直接宏口径）**：`macro.finished` 只在该 invocation 已确定 outcome、且所有**已接受**的设备效果都收到各自唯一终态后发出；已派发在途时保留 invocation 与效果归因，取消先定 `outcome_us`（`Cancelled(GrantRevoked/ApprovalRevoked/CallerCancelled/Host/...)`），迟到的已派发回执只更新 `device_end_us`，排空后才 `finished_us` 与 `macro.finished {drained:true,outcome_us,device_end_us,finished_us,...}`。没有在途设备效果的调用（包括 r3 已撤回的 kernel 队列未派发效果）立即 finalized；并发 `max_inflight>1` 时，未派发的第二条可先以 cancelled 完成，首条已派发 held 的调用必须等自己的 receipt 后再 finished，期间 `round.aborted` 也随各自排空发出，`last_macro_result` 只跟着最后一次完成更新。已派发迟到的**成功**回执只在 `steps[]` 记该步骤实际 Done 一次，`kind` 仍为 `cancelled`/outcome 不变，不复活、不重放；迟到 **unknown** 也按归属记录最后一次终态与 `uncertain:true`，若该调用先已被取消则结果可为 `kind:"cancelled"` 且 `uncertain:true`（不改成 failed/returned）。
- **信号子轮的授权生命周期**：具名 program 目标（解析为 `Target::Function`）的 signal 子轮仍沿用内核既有的调用者授权令牌：调用者一旦自然结束（例如 `once` / `max_fires` 用尽触发 `Slot::stop`）其 slot grants 会被撤销，已经开始的 signal 子轮可能随令牌取消。需要子程序在宏返回后继续独立完成的配置应让直接 Trigger 保持运行（`auto` 等）。这是既有契约调用权限语义，不是直接目标新增的特例。

### 12.3 测试覆盖

`kernel/tests/direct_macro.rs` 用正式 `HostConfig::check` 文本配置（`target.kind="macro"`）跑通：Ring 1 模型 `define` 发布 `"7"` 并 grant 给 `T2` 后直接 click；无模型配置也能运行；null 版本跟最新未退役、pin 固定版本、错版本/退役/未发布拒绝；latest 撤销 grant 或批准后不向老版本回退；无 `use`/无 `run`（配置拒绝 + 撤 RUN 停后续 + 撤 RUN 取消在途）、缺参数；program+signal+model 三步复用现有 runner；设备失败与 uncertain 不重放；grant/批准在途撤销；auto/once/显式 Grace 生命周期与事件链。r2 新增并发回归：同一直接 Trigger `max_inflight=4` 下 A 设备 unknown / B applied → A failed 且 `uncertain:true`、B returned 无 `uncertain`、`last_macro_result` 只对应最后完成的那次；同一 ModelRound 两个 `macro` intents 并发 A unknown / B applied 独立标记，并验证模型路径 `macro.invoked.direct:false` 与 `caller_round`。r3 新增并发取消回归：同一直接 Trigger `max_inflight=4`、首条已派发并 held、第二条已提交 kernel 本地 lane 但等 HID 未派发，在 use grant/批准/RUN/显式 `MacroRunner::cancel`/estop 取消后，只有首条已派发 receipt 收一次 unknown、`device.acts()` 保持 1、零第二 dispatch、in-flight 归零；grant 重新授权后下一次新调用干净 returned。整合 main T8 后（`full-direct-macro-integration`）进一步对齐排空时序：释放 held 回执前只允许已撤回未派发的第二 invocation 先 cancelled finalized（无 uncertain，首条仍 drain，不能提前等两条 `macro.finished`）；释放首条未知回执一次后首条才 finished，断言其 `kind:"cancelled"` 且 `uncertain:true`、`outcome_us <= device_end_us <= finished_us`、`drained:true`、unknown 归属原 invocation seq 在 finished 前、`last_macro_result` 对应首条、零第二 dispatch、inflight=0；单条撤销场景同时覆盖迟到 **applied** 成功回执（RUN 撤权、批准撤销 v2）仍保持 Cancelled、无 uncertain、steps 记实际 Done 一次；单条 grant 撤销场景覆盖 cancelled+unknown。失败测试改为断言合并后更强的具体设备原因 `the device said no`（保 Rejected 且不再使用旧通用文本），并确认普通拒绝不标 uncertain。迁移 `kernel_contract` 原先断言 `MacroUnsupported` 的用例为正向注册 + 缺 RUN 拒绝 + 缺 `target.macro` 校验。W3 的 35 个流式宏测试与 34 个 `macro_steps` 测试保持通过。整合后 `host::config::tests::management_is_an_explicit_ring_one_model_opt_in` 的陈旧 `not implemented` 断言同步更新：直接 macro target 本身正常解析（`TargetKind::Macro {id:7,version:1}`, `management` 默认 false），但 `management:true` 仍因不是 Ring 1 LLM target 在 `triggers[0].management` 被拒；management 仅对 Ring 1 LLM 开启的负例全部保留。


- **跨轮归因（T8）**：`macro.invoked`/`macro.step`/`macro.model.request`/`macro.finished` 在 `data` 带 `origin:"macro"`、`root_round`、`parent_round`、`invocation`；`macro.step` 的 `entries[]` 与 `macro.finished.steps[]` 给出步骤 `step_ticket`、效果 `stream:[kernel,sequence]`、程序/信号 `child_round`/`child_rounds` 与终态 `status`。每个宏效果在 `macro_host::effect` 里分配调用内局部 `effect_id`：每次调用持有独立单调计数器，从 1 起、每接受一个效果加 1，单次调用内即使前一效果已终结也不复用/不回退（顺序两个效果步骤得到 `[1,2]`）；新调用/重试是新 `invocation`，从 1 重新开始，并发宏之间也可同为 1 但因 `invocation`/`stream` 不同绝不串账。效果同时以 `(invocation, effect_id, step)` 和唯一内核 `stream` 记账；`device_bridge` 在派发前登记 `MacroEffectOrigin`，queued/dispatched/applied/rejected/uncertain 全部带 `round:null` 与同一组归属字段、设备 `ticket`。`DeviceBridge` 还保留实际设备终态（Applied/Rejected/Uncertain），因此宏步骤遇到不确定结果报告 `StepError::Uncertain` 而不是被脱敏成拒绝；终态事件在失败/迟到路径仍只结算一次。程序或信号步骤产生的子轮在 `round.started`、`round.finished`/`aborted` 带 `origin:"macro_step"`、`root_round`、`parent_round`、`invocation`、`step`、`via`。`macro.finished` 分开给 `started_us`、`outcome_us`、`device_end_us`（无设备效果时 `null`）、`finished_us`（排空后事件时刻）与 `drained`；父轮没有直属动作时 `first_action_us`/回执保持空，不拿宏效果代填。模型步骤的 `macro.model.request` 另带 `deadline_us`（绝对期限），`macro.step`/`macro.finished.steps[]` 的模型条目在收到 provider `Completed{usage}` 时带 `usage` 原始对象。`Projection`/`browser/panel.html`/`LatencyReport` 区分直属与派生效果：派生只计入直接父轮 `derived_effects`，`effects_without_round` 只保留真正未归属事件；`Report.derived_effect_events`、`Report.derived_effects` 与父轮 `derived_effects` 对齐，`overall.device_commit` 对每个应用效果只取样一次。字段与口径详见 `docs/OBSERVABILITY.md` 2.1/4/5。

