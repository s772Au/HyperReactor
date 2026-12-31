# 协议解析：Functions / Compact / Symbols → 意图

本文是 `kernel/src/host/parser.rs` 与 `kernel/src/host/intent.rs` 的规范说明，对应 `docs/ARCHITECTURE.md` 第 6 节“协议解析 → 意图”。解析器只做三件事：把模型输出变成意图、给意图编号、拒绝格式错误的输入。权限、资源仲裁、时效与最终验证不在这里，见后续任务。

实现与本文的一致性由 `kernel/tests/host_parser.rs` 保证。

## 1. 意图词汇

每条意图是 `Intent { seq, kind }`。`seq` 从 1 起，在一轮内按封口顺序每次加 1。`after` 引用的就是 `seq`。

| 意图 | 字段 | 含义 |
|---|---|---|
| `Effect` | `op`、`target`、`text`、`count`、`window`、`restore`、`after`、`resources` | 设备效果，见第 6 节 |
| `Manage` | `tg` | Trigger 管理命令，保留 tg 原文；语法解析与执行在后续任务 |
| `Macro` | `id`、`args` | 运行已发布的宏。Compact 使用十进制编号文本，JSON 命令使用宏名并可指定版本。Ring 2 选择器的 `run(op)` 使用宿主发布的路由名。`args` 为空表示没有参数 |
| `Define` | `target`、`code`、`steps` | 向 `target` 发布宏 `code`；`steps` 为空表示撤回。`steps` 是规范化后的命令对象数组 |
| `Signal` | `to`、`payload` | 向具名目标发信号 |
| `Call` | `to`、`args` | 调用具名入口并等待一次回复 |
| `Reply` | `value` | 回复发起本轮的调用 |
| `Edit` | `Vec<EditOp>` | 上下文编辑：`Keep(n)`、`Delete(n)`、`Edit(n, text)`，共用一个从零开始的游标，`n ≥ 1` |
| `Sql` | `query`、`args` | 归档只读查询 |
| `Program` | `program`、`function`、`args` | 运行宿主注册的程序；`program` 是不透明字符串（编号文本或源文本），`function` 是可选入口名 |
| `Text` | `String` | 可见但不执行的文本 |
| `Wait` | 无 | 屏障：此前封口的意图全部终结后才放行后续意图 |
| `End` | 无 | 本轮结束标记 |
| `Renew` | 无 | 续订来源 Trigger |

`Define` 是词汇表之外新增的一项：浏览器形状的 `define`（发布宏）与 `run`（运行宏）语义不同，都映射到 `Macro` 会让执行器无法区分发布与调用。

## 2. 公共规则

- **数量上限**：一轮内由模型命令产生的意图最多 128 条，第 129 条返回 `TooMany`。传输完成事件产生的 `End` 不是命令，不计入。
- **大小上限**：一条命令的原始字节数最多 65536。Functions 计工具参数字节数；Compact 计封口前不含 `;` 的片段字节数；Symbols 每条 1 字节。超限返回 `TooLarge`，Compact 与 Functions 在字节累积过程中就报错。
- **`after`**：只允许出现在 `Effect` 命令上，最多 32 项。只能引用本轮更早且已封口的 `seq`：引用 0 返回 `DependencyUnknown`；引用本条或更晚的序号返回 `DependencyForward`；同一序号重复返回 `DependencyDuplicate`。流式解析时，超出已封口范围的编号与前向引用不可区分，一律按前向引用报错。
- **`after` 引用非效果意图**：合法。解析器只校验序号；被引用的非效果意图一律视为已满足，共 13 类：`Text`、`Wait`、`Manage`、`Renew`、`End`、`Macro`、`Define`、`Signal`、`Call`、`Reply`、`Edit`、`Sql`、`Program`。非效果命令自己不能带 `after`：`Macro`、`Call`、`Program` 等带 `after` 返回 `Unsupported`。
- **传输序号**：宿主按到达顺序传入单调递增的传输序号。序号不大于已处理的最大值时，该事件被忽略，不重放、不报错。
- **封口即意图**：一条命令一旦封口并通过校验就是意图，之后再出现格式错误不会撤销它。同一次调用里错误之前封口的意图随错误一起返回（`Step.intents`）。
- **出错即关闭**：任何错误之后解析器关闭，后续调用返回 `Closed`，`finish` 返回 `Closed`。宿主据此中止流。
- **流的结束**：`Completed` 事件产生 `End`。`finish` 要求见过 `Completed` 且没有未封口的输入，否则返回 `Incomplete`。
- **文本与推理增量**：Functions 解析器对文本增量、推理增量、`Other` 事件和非 `function_call` 的条目一律不产出意图。Compact 与 Symbols 只解析 `output_text` 增量；其中出现工具调用事件返回 `UnexpectedEvent`。

## 3. Functions：统一 JSON 命令模式

一条命令是一个 JSON 对象：可选的 `after`、可选的 `resources`、恰好一个操作键。操作键的值是该操作的参数对象。未知键、缺少参数、参数类型不对都是 `Malformed`；多于一个操作键也是 `Malformed`。
Functions 读取原始参数字节时逐层检查对象。同一对象内的键在 JSON 转义解码后必须唯一，重复即返回 `Malformed`，不产生意图。不同对象可各自使用同名键。上游若已把原文合并为对象，这一步无法恢复被覆盖的字段。

### 3.1 规范形式

| 操作键 | 参数 | 产出 |
|---|---|---|
| `click`、`dblclick`、`hover` | `{"x":i32,"y":i32}` 或 `{"id":n}` | `Effect` |
| `move` | 同上，可选 `"restore":bool` | `Effect`；`restore` 缺省为 false |
| `drag` | `{"from_x":i32,"from_y":i32,"to_x":i32,"to_y":i32}` 或 `{"id":n,"to_x":i32,"to_y":i32}` | 必须选择一种起点。旧单点或单编号命令仍能解析，执行时明确拒绝，不推断第二个端点 |
| `scroll` | `{"x":i32,"y":i32,"text":"dx,dy"}` 或 `{"id":n,"text":"dx,dy"}` | 执行需要位移。点和对象分别使用 `scroll_at` 与 `scroll` 入口 |
| `hold_key` | `{"text":s}` 或 `{"key":s}` | `Effect`；键名原样保留，由适配器解释；空或纯空白是 `Malformed`；数值键码 `{"code":n}` 是 `Unsupported` |
| `hold_button` | `{"text":s}` 或 `{"button":s}` | `Effect`；`left`、`right`、`middle`、`x1`、`x2`。`button` 是内核的参数名 |
| `focus` | `{"window":u64,"restore"?:bool}` | `Effect`；无目标 |
| `virtual_click` | `{"window":u64,"x":i32,"y":i32}` | `Effect`；坐标点 |
| `fill` | `{"x":i32,"y":i32,"text":s}` 或 `{"id":n,"text":s}` | 点和对象分别使用 `fill_at` 与 `type` 入口。仍可解析旧式 `{"text":s}`，设备桥因缺少目标拒绝执行 |
| `press`、`key_down`、`key_up`、`speak`、`display`、`announce` | `{"text":s}`，非空 | `Effect` |
| `capture` | `null` 或 `{}` | `Effect` |
| `any` | `{"ids":[n…],"count":1}` | `Effect`；`ids` 非空、互不相同、不超过 128（与模型菜单 `maxItems=128` 一致）；`count` 必须恰为 1，缺失/0/大于 1/非整数拒绝，`count>1` 返回 `Unsupported`（多选未交付） |
| `track` | `{"id":n,"method"?:m}` 或 `{"name":s}` | `Effect`；数字 `id` 形式保留对象引用 `object:<id>:<m>`（`m` 为 `last_position` 默认或 `constant_velocity`）；`name` 单独使用（不得与 id/method 混用，去空白后非空、≤8192 字节/MAX_TEXT、无控制字符；配置 `tools.vision.tracks[].name` 同样校验，按原样匹配不自动 trim），原样传给 track 工具，寻址宿主绑定的 `tools.vision.tracks[].name`。P04：可再加可选 `algorithm`（安全算法名）与 `version`（正整数 pin）；`algorithm` 可与 `id` 或 `name` 同用，`method` 与 `algorithm` 互斥，`name+method` 仍 Malformed，`version` 必须有显式 `algorithm` 或旧 `method`。只接受宿主 enabled、已注册工厂且调用者可见的算法；json 字段/versions 校验在 track_body 内、候选查询/设备动作之前（详见 `docs/TRACKING.md`）。 |
| `tg` | `{"cmd":s}` | `Manage`；`s` 去空白后非空，不超过 8192 字节 |
| `macro` | `{"id":s,"args"?:[…]}` | `Macro` 的宏名为 1 至 64 个 ASCII 字母、数字、`_`、`-` 或 `.`。可在名称后加 `@版本`，如 `click_t2@1`。版本是无前导零的正十进制 u32。单独传 `version` 或其他多余参数会报错 |
| `define` | `{"target":s,"code":c,"steps":[…]}` | `Define`；`c` 是单个大写字母 A–Z，`steps` 不超过 16 条 |
| `signal` | `{"to":s,"payload"?:v}` | `Signal`；载荷序列化后不超过 2048 字节，缺省为 `null` |
| `call` | `{"to":s,"args"?:v}` | `Call` |
| `reply` | 任意 JSON 值 | `Reply` |
| `edit` | 规范值 `[op…]`，非空；Functions 工具的**参数对象**是 `{"ops":[op…]}`（见 §3.3） | `Edit`；每项是单键对象 `{"Keep":n}`、`{"Delete":n}` 或 `{"Edit":[n,s]}` |
| `sql` | `{"query":s,"args"?:[…]}` | `Sql` |
| `program` | `{"program":s\|n,"function"?:s,"args"?:[…]}` 或 `{"id":s\|n,…}` | `Program`；`program` 非空且不超过 2048 字节 |
| `text` | 字符串 | `Text` |
| `wait` | `{"ms":n}`，`1 ≤ n ≤ 3000` | `Wait` |
| `end` | `null` 或 `{}` | `End` |
| `renew` | `null` 或 `{}` | `Renew` |

对象编号 `n` 是本轮观察里从 1 起的编号。整数按 JavaScript 的读法解析：`1.0` 与 `1e2` 算整数，小数与超出范围的数是 `Malformed`。原生形状例外，见 §3.2。

`resources` 是显式资源声明，只允许出现在 `Effect` 命令上，见第 6 节。`window` 只在 `focus` 与 `virtual_click` 上出现，`restore` 只在 `move` 与 `focus` 上出现；其它操作带这两个参数是 `Malformed`。

宏步骤 `steps` 的每一项是一条命令，只允许设备效果（含 `hold_key`、`hold_button`、`focus`、`virtual_click`）、`signal`、`program`、`wait`；不允许 `resources`、管理类操作、`end`、嵌套 `define`。旧式 `define` 的某个步骤可带同级 `after` 数组：整数是从 0 起的步骤下标，字符串是 `s0` 这样的步骤 id；被依赖的步骤必须已成功，失败、不确定或跳过都会让后继跳过，引用未知步骤或成环在发布时被明确拒绝。`after` 不携带 `resources` 等其它字段；需要输出、分支、参数或自定义步骤 id 时改用完整宏定义。步骤在解析时校验形状并规范化；只有“单个受支持操作 + 可选 `after`”的旧式步骤走规范化，带额外同级字段（如 `{"click":…,"id":"x"}`）、多个操作、非对象或其它不可表达的旧式步骤会原样转交宿主 `legacy_def`，在发布前以调用轮次的 `intent.refused` 给出明确原因（零发布、零绑定、零动作），不再以解析器的 `malformed command` 中止整轮模型流。执行器在运行时再按当时的观察与注册表校验。无 `after` 的步骤保持并行；`signal` 步骤成功只承诺投递，不代表下游完成，需要回执时用 `program` 步骤或完整宏的显式 `after`。

### 3.2 两种现有形状

两种现有形状都归一到上面的规范形式，产出相同意图。

**内核原生形状** `{"action":<动作>}`，对应 `kernel/src/tools.rs` 的 `Command`：

| 原生动作 | 规范形式 |
|---|---|
| `{"click":{"x":1,"y":2}}` | `{"click":{"x":1,"y":2}}` |
| `{"move":{"x":1,"y":2}}`、`{"move":{"x":1,"y":2,"restore":false}}` | `{"move":{"x":1,"y":2}}` |
| `{"move":{"x":1,"y":2,"restore":true}}` | 相同 |
| `{"drag":{"from_x":1,"from_y":2,"to_x":3,"to_y":4}}` | 相同 |
| `{"drag_object":{"object":7,"to_x":3,"to_y":4}}` | `{"drag":{"id":7,"to_x":3,"to_y":4}}` |
| `{"hold_key":{"code":3}}` | `Unsupported`：数值键码没有浏览器映射 |
| `{"hold_button":{"button":"left"}}` | `{"hold_button":{"text":"left"}}` |
| `{"focus":{"window":7,"restore":true}}` | 相同 |
| `{"virtual_click":{"window":7,"x":1,"y":2}}` | 相同 |
| `{"type":{"text":s}}` | `{"fill":{"text":s}}` |
| `{"speak":{"text":s}}`、`{"display":{"text":s}}`、`{"announce":{"text":s}}` | 同名操作 |
| `"capture"` | `{"capture":null}` |

原生形状的映射以上表为准。`hold_key` 只接受键名，数值 `code` 返回 `Unsupported`。内核的 `Key(u8)` 是不透明键码，浏览器适配器把 `text` 原样传给 Playwright 的 `keyboard.down`，十进制字符串会被静默误读为数字键。

原生形状与内核的 `Action`、`Command` 一样拒绝未知字段：动作参数里出现该动作没有的字段，或命令级出现 `resources`，都返回 `Malformed`（例如 `{"action":{"click":{"id":3}}}`）。`{"action":{"capture":null}}` 是单元变体的对象写法，被接受。浏览器形状不受这条限制。

原生形状的整数也不接受浮点字面量：动作参数里的 `1.0`、`1e2` 和 `after` 里的 `[1.0]` 都是 `Malformed`，`after` 的元素还必须在 u32 范围内（内核的 `Action`、`Command` 的整数反序列化不接受浮点）。浏览器形状仍按 JavaScript 的读法解析整数。

**浏览器形状**（`browser/run.mjs` 的 `validate` 与 `lineAction`）：

| 浏览器命令 | 规范形式 |
|---|---|
| `{"click":3}` | `{"click":{"id":3}}` |
| `{"track":5,"method":"constant_velocity"}` | `{"track":{"id":5,"method":"constant_velocity"}}` |
| `{"track":"go"}` | `{"track":{"name":"go"}}`（配置绑定名，例：`tools.vision.tracks[0].name="go"`） |
| `{"track":5,"algorithm":"kalman_v1","version":1}` | `{"track":{"id":5,"algorithm":"kalman_v1","version":1}}`（P04 数值引用；新算法不改旧 id/method 形状） |
| `{"track":"go","algorithm":"kalman_v1"}` | `{"track":{"name":"go","algorithm":"kalman_v1"}}`（P04 为配置绑定新建 kalman_v1 轨迹，旧绑定不变） |
| `{"fill":3,"text":"x"}` | `{"fill":{"id":3,"text":"x"}}` |
| `{"any":[1,2],"count":1}` | `{"any":{"ids":[1,2],"count":1}}`（`count` 必须为 1；大于 1 返回 `Unsupported`，多选未交付） |
| `{"look":true}` | `{"capture":null}` |
| `{"done":true}` | `{"end":null}` |
| `{"memory":"note"}` | `{"text":"note"}` |
| `{"run":"A"}` | `{"macro":{"id":"A"}}` |
| `{"emit":"T1","message":"x"}` | `{"signal":{"to":"T1","payload":"x"}}` |
| `{"sql":"SELECT 1"}` | `{"sql":{"query":"SELECT 1"}}` |
| `{"program":"…"}` | `{"program":{"program":"…"}}` |
| `{"define":"T2","code":"A","steps":[…]}` | `{"define":{"target":"T2","code":"A","steps":[…]}}` |
| `{"tg":"+"}` | `{"tg":{"cmd":"+"}}` |
| `{"wait":100}` | `{"wait":{"ms":100}}` |
| `{"edit":[…]}` | 相同 |

`{"tg":"+","afterMs":100}` 返回 `Malformed`，见第 9 节。

### 3.3 工具名

普通 `macro` 未指定版本时选择最高的未退役版本。指定版本时只检查该版本。宿主在调用时核对本轮和当前的允许清单、版本状态及授权，拒绝后不会改用其他版本。正式 Ring 2 选择器仅接受本轮菜单列出的 `run({"op":"名称@版本"})`，即使引用同一版本，直接调用 `macro` 或给 `run` 传入命令包装也会被拒绝。

传输事件带工具名时：

- 参数本身是完整命令（含 `action`，或含 `text` 以外的操作键）：工具名是已知操作时必须与命令的操作一致，否则返回 `ToolMismatch`；工具名为空或不是已知操作（宿主自定义的包装工具）时不限制。
- 参数只是该操作的参数（不含操作键）：工具名是已知操作时，参数整体作为该操作的参数对象，顶层的 `after`、`resources` 提升为命令级字段。例如工具 `tg` 的 `{"cmd":"+"}`、工具 `click` 的 `{"x":1,"y":2}`、工具 `speak` 的 `{"text":"hi"}`、工具 `fill` 的 `{"id":3,"text":"hi"}`。`text` 是多个操作的参数名，所以工具名是已知操作时，参数里出现 `text` 不使它成为命令；`{"text":s}` 只有在工具名为空或未知时才是 `Text` 命令。
- 工具 `edit` 的 Functions schema 仍以 `{"type":"object","properties":{"ops":{"type":"array","items":{"type":"object"}}},"required":["ops"],"additionalProperties":false}` 为结构骨架，因为 function 工具的 `parameters` 必须是描述参数对象的 schema，不能以顶层数组作参数 schema。为让模型仅从工具说明就能构造合法参数，tool description、`ops` 属性 description、items description/examples 显式列出三种单键 canonical 操作：`{"Keep":N}`、`{"Delete":N}`、`{"Edit":[N,"text"]}`；N 是正整数（>=1），每个操作对象恰有一个键，键名大小写精确，`Edit` 值是两元素 `[N,文本]`，并明确不是 `{"op":"Keep"}` 之类包装。这些只是标准 description/examples 注解：不添加 provider 敏感的 `oneOf`/`anyOf` 约束，不改变外层 object/required/additionalProperties，也不改变下列 parser 校验。参数恰为 `{"ops":[op…]}` 时先取出 `ops`，再走与规范 `edit` 完全相同的校验并产出 `Edit`；`ops` 缺失、非数组、空数组、操作项非法、额外字段等仍返回 `Malformed`，本处不归一化或放宽；`after` 是既有命令级字段，edit 不能携带它，保持原有的 `Unsupported("after is only valid on an effect")` 分类。工具 `edit` 的旧原始数组参数 `[op…]` 继续兼容；显式命令包装 `{"edit":[op…]}` 仍按完整命令路径处理，二者产出相同 `Edit`。
- 工具 `run` 且参数只有 `{"op":s}`（Ring 2 选择器轮次的唯一工具，`prompt.rs:509-513`）：产出 `Macro { id: s, args: [] }`。`op` 是宿主发布的路由名/宏标识，解析器只要求它是非空字符串；正式 `execution: "macro_selector"` 档下它是 `id@version` 的版本钉死枚举项（宿主 `macro_host::refresh_selector` 刷新），实验 `register_executor` 档下它仍是路由名。`args` 为空，`Macro` 的返回值如何作为工具结果由宿主执行器负责。`op` 不是非空字符串，或还有其它键时返回 `Malformed`。
- 工具 `text` 或 `memory` 且参数恰为 `{"text":s}`：产出 `Text(s)`；带其它键或 `s` 不是字符串时返回 `Malformed`。
- 其余情况：工具名为空返回 `Malformed`，否则返回 `Unsupported`。

### 3.4 封口与重放

- 参数增量按调用累积，不产出意图。`FunctionArgsDone` 或 `function_call` 条目的 `ItemDone` 封口一次调用并产出意图。
- `ItemAdded` 记录工具名，并把条目 `id` 与 `call_id` 关联起来：参数事件按条目 id 到达、完成事件按调用 id 到达时归到同一次调用。
- 已声明的 `call_id` 不能改作其他调用的条目别名。`ItemDone` 首次提供 `call_id` 时，解析器先迁移该条目下已有的工具名和参数增量，再检查完整参数。两个编号各自已有参数缓冲时返回 `Conflict`，不拼接或执行。
- 封口事件的参数非空时以它为准；为空时用累积的增量；两者都为空时按 `{}` 处理。累积的增量与封口参数不一致返回 `Conflict`。
- 已封口的调用再次封口：内容相同则不产出意图，内容不同返回 `Conflict`。
- 已封口之后到达的参数增量：是已封口参数的片段则忽略，不是则返回 `Conflict`。
- `custom_tool_call` 条目（`ItemAdded` 或 `ItemDone`）返回 `Unsupported`：这类条目没有接入，不能让模型等待一个永远不会有的结果。
- `End` 之后不再接受新命令，返回 `Closed`。
- `Completed` 到达时仍有未封口的调用，返回 `Incomplete`。

## 4. Compact

增量文本，按 `;` 封口。每条完整指令立即产出，不等后续文本。

**模型可见指令只列原始单字母语法，不把英文动词当作命令标签。** `Profile::Compact` 的 instructions 为 raw grammar：`Actions first. Commands only. No labels or commentary. Each command ends with ;. Raw grammar: C x y; S text; A id; [R;]`；其中 `R;` 只在允许续订提示（`hint=true`）时出现。`Click`、`Speak`、`Run listed macro`、`Renew` 不是线上命令前缀，例如 `Speak S ACK;` 必须继续返回 `Malformed`，不会为兼容提示词而放宽解析器或改变协议语义。回归测试在 `kernel/src/inference.rs` 锁定 instructions 与解析行为。

```
指令     := 指令体 ';'
指令体   := 'C' ' ' x ' ' y | 'S' ' ' text | 'A' ' ' id | 'R'
```

| 指令 | 意图 | 规则 |
|---|---|---|
| `C x y;` | `Effect` click，坐标点 | `x`、`y` 是 i32，两项，以空白分隔 |
| `S text;` | `Effect` speak | `S` 后一个空格，其后全部是文本，去空白后非空 |
| `A id;` | `Macro { id, args: [] }` | `id` 是 u32 十进制，规范化成无前导零的文本 |
| `R;` | `Renew` | 指令体去空白后正好是 `R` |

- 指令体两端空白忽略；空指令（`;;`）是格式错误。
- 不支持转义，文本里不能有 `;`。
- 其他指令字母（包括待定的 `D`、`X`、`E`）是格式错误。
- 输入是字节流，UTF-8 只在封口时校验；一条指令的片段超过 65536 字节立即返回 `TooLarge`。
- 流结束时剩余片段去空白后非空，返回 `Incomplete`。

## 5. Symbols

- 宿主预先把 ASCII 字母数字绑定到意图，绑定在构造时给出：代码必须是 ASCII 字母或数字且互不相同，否则返回 `Symbol`。`+` 保留给续订。
- 每个字节到达即产出：绑定的字符产出对应意图，`+` 产出 `Renew`。同一字符重复出现就是重复执行。
- `+` 只能出现在结尾；它之后再出现任何字节返回 `Symbol`。
- 非法字符或未绑定的字符返回 `Symbol`。
- 同轮最多 128 条。

## 6. 效果与内核资源类别

`Effect` 的资源类别是 `op` 的固有类别加上命令显式声明的类别。显式声明只能增加，不能减少：声明缺少固有类别时返回 `Resource`；声明重复、含未知类别或出现在非效果命令上返回 `Malformed`。

内核只把 `extra = declared − required` 作为显式粗类租约（闭集仍是 `hid`/`virtual`/`voice`/`hud`/`view`）：固有类别继续由动作 claim 表示，未声明额外类的动作保持既有细粒度并行。`hid` 与所有非 output/virtual 的动作 claim 互斥；`virtual` 与任意窗口的 virtual claim 互斥；`voice`/`hud`/`view` 与对应 output 位互斥；同类租约互斥，不同类不互相阻塞。额外类与动作 claim 在派发时一起原子取得，完成/失败回执或最终 guard 否决时随 ticket 释放；等待者不占租约，`after` 先于授予。`any`/`track` 的额外类经工具负载绑定到最终本地 click。Compact/Symbols 没有显式 `resources` 语法，宏步骤仍拒绝 `resources`。

**优先级与公平轮次（阶段 2）**：每个轮次在 `open_round` 从自己的配置快照取 `schedule.priority` 并换算成内核仲裁序 `rank = 129 − priority`（数值大者先；默认 1→128，与旧默认及无配置的 legacy 轮次对齐；0→129）。旧 `set_priority` 保留数值小者更急的语义并同时设为仲裁序；`Job.priority` 与输入叠层仍是旧 u8（阶段 2 不改其比较）。`reserve` 先按既有规则筛出依赖已成功、权限/时效合格且 guard 路径允许的候选，再从资源（动作 claim 与显式额外类租约）可用者中按“公平轮次优先，其次 rank 小者，其次原 round/call 到达序”选一个并原子授予；等待者不占任何租约，Running 不被抢占，不同资源的低优先级仍可并行，`after` 未满足的调用既不可授予也不计公平计数。被严格更高优先级且资源冲突的授予越过的就绪等待者累计 4 次后提升为公平轮次（`promoted_at` 单调、只升不降，多个公平轮次按提升序后到达序 FIFO）；撤销/取消/超时/拒绝的等待者、被取走 turn 的轮次以及不冲突的授予不计。priority 不绕过准入或资源租约。

| `op` | 固有资源类别 | 对应内核权限 | 适配器 `act.op` |
|---|---|---|---|
| `click`、`dblclick`、`fill`、`press`、`key_down`、`key_up`、`move`、`drag`、`scroll`、`hover` | `hid` | `HID` | 同名 |
| `hold_key`、`hold_button`、`focus` | `hid` | `HID` | 同名；`focus` 与物理 HID 互斥，与内核一致 |
| `virtual_click` | `virtual` | `VIRTUAL` | 同名 |
| `any`、`track` | `hid`、`view` | `HID`、`VIEW` | 目标由内核在提交前选定 |
| `speak` | `voice` | `TTS` | 内核 builtin |
| `display` | `hud` | `HUD` | 内核 builtin |
| `announce` | `voice`、`hud` | `TTS`、`HUD` | 内核 builtin |
| `capture` | `view` | `VIEW` | 内核 builtin |

`CAPTURE` 表示修改采集配方，不是效果占用的资源。

`target` 的五种取值：空（当前焦点、当前指针位置或输出通道）、坐标点、对象编号、追踪引用（编号加方法）、集合选择器（`any` 的候选集合；首版契约一次只选一个成员，`count` 固定为 1，多选未交付）。

## 7. 错误

| 错误 | 触发条件 | 宿主动作 |
|---|---|---|
| `Malformed` | 不是 JSON、类型不对、未知或缺少参数、多于一个操作键、参数超出取值范围、原生形状里的未知字段或浮点字面量 | 中止流 |
| `Unsupported` | 格式正确但不在统一模式内，错误里带原因：数值键码（`hold_key` 的 `code`）、非效果命令带 `after`、`custom_tool_call` 条目、宏步骤里的管理类操作或 `end`、未知的工具名 | 中止流 |
| `ToolMismatch` | 工具名与命令的操作不一致 | 中止流 |
| `UnexpectedEvent` | 文本协议里出现工具调用事件 | 中止流 |
| `TooLarge` | 一条命令超过 65536 字节 | 中止流 |
| `TooMany` | 一轮超过 128 条命令 | 中止流 |
| `DependencyUnknown`、`DependencyForward`、`DependencyDuplicate` | `after` 引用 0、未封口的序号或重复 | 中止流 |
| `Resource` | 显式声明缺少固有资源类别 | 中止流 |
| `Symbol` | 未绑定或非法的符号字符；`+` 不在结尾；绑定表非法 | 中止流 |
| `Conflict` | 已封口的调用以不同内容再次到达；封口后的参数增量不是已封口参数的片段 | 中止流 |
| `Closed` | 解析器已出错，或本轮已结束 | 停止喂入 |
| `Incomplete` | 流结束时没有 `Completed`，或仍有未封口的输入 | 按断流回收 |
| `Transport` | 传输层报告失败 | 按失败回收 |

## 8. 宿主接入

- `host::parser::Event` 与 `docs/ARCHITECTURE.md` 第 8 节的 `TransportEvent` 同形，在本模块内本地声明，不依赖传输模块。宿主把传输事件映射到它，并把传输序号作为 `feed(seq, &event)` 的第一个参数传入。序号必须递增；没有序号的传输由宿主自己计数。
- `ItemAdded`、`ItemDone` 的值可以是条目本身，也可以是带 `item` 字段的整条事件数据。
- `feed` 返回 `Step { intents, error }`：先处理意图，再按 `error` 决定是否中止。`into_result()` 把出错的那次调用当作整体，出错前封口的意图随之丢弃。
- 文本协议另有字节级入口 `delta(seq, &[u8])`，Functions 有 `args_delta(seq, call_id, &[u8])`，宿主可以逐字节喂入。
- `Parser::new(protocol)` 按轮次的输出协议选择解析器；Symbols 用 `Parser::symbols(bindings)` 绑定。

## 9. 取舍与证据

| 事项 | 冲突 | 采用 | 证据 |
|---|---|---|---|
| `after` 的含义 | 内核原生形状引用调用 ID（`tools.rs:842-850`），浏览器形状引用从 1 起的命令序号（`run.mjs:641-643`） | 统一引用意图 `seq`（封口顺序）。`DESIGN.md:60-62` 的示例里 ID 与封口顺序一致 | 任务简报“公共规则” |
| `fill` 与 `type` | 浏览器旧 `fill` 必须带对象编号，文本不超过 128 字节且不含控制字符（`run.mjs:222-228`）；内核 `type` 无目标、无限制（`tools.rs:69-71`） | 目标可选；解析器不限制文本，设备侧限制由执行器与适配器在提交前校验。适配器 `fill` 同时接受 `object_id` 与坐标 `at`（绑定该点最上层命中的文本控件，见 `docs/ADAPTER-PROTOCOL.md`） | `docs/ARCHITECTURE.md` 第 7 节 |
| `tg` 的 `afterMs` | 浏览器允许 `+` 带 0–60000 的延迟续订（`run.mjs:611-618,491,772`）；tg 语言没有延迟续订 | 拒绝（`Malformed`） | `docs/ARCHITECTURE.md` 第 4 节 |
| 原生 `hold_key`、`hold_button`、`focus`、`virtual_click`、`move.restore` | 初版判为 `Unsupported`；Lead 修订契约后，适配器 `act.op` 与 `act` 请求已有对应项 | 接受 `hold_button`、`focus`、`virtual_click`、`move.restore`：新增四个 `Op`，`Effect` 增加 `window`、`restore`；按钮名放进 `text`。`hold_key` 见下一行 | Lead 的 T05a 修订请求；`tools.rs:43-85` |
| `hold_key` 的键码 | 十进制字符串会被浏览器适配器静默误读（Playwright 把 `"3"` 解释为数字键 3）；内核 `Key(u8)` 是不透明键码，没有统一映射表（`input.rs:20-25`） | 只接受键名（`text` 或 `key`），原样保留；数值 `code` 返回 `Unsupported`，不转成字符串 | Lead 的第二次修订 |
| Ring 2 的 `run` 工具 | 选择器轮次只给模型工具 `run`，参数 `{"op":名字}`（`prompt.rs:509-513`），统一模式里没有对应形状；工具名 `run` 又是浏览器的宏别名 | 工具 `run` + `{"op":s}` 产出 `Macro { id: s, args: [] }` | 复核报告 D1，Lead 裁决 |
| 带 `text` 参数的工具 | 工具名是已知操作、参数里带 `text` 时被误判成 `Text` 命令 | 工具名是已知操作时，`text` 不使参数成为命令 | 复核报告 D1 |
| 原生形状的未知字段 | 解析器比内核 `Action`、`Command`（`deny_unknown_fields`）宽 | 原生形状拒绝未知字段与 `resources` | 复核报告 D6 |
| `after` 引用非效果意图 | 执行器需要一条明确规则 | 全部 13 类非效果意图都视为已满足；非效果命令自己带 `after` 仍被拒绝 | 复核报告 D4、N4，Lead 裁决 |
| Ring 2 `run` 产出的 `Macro` | `op` 是路由名，与“本轮发布的宏”不是同一机制 | 词汇与文档写明 `id` 也可以是路由名、`args` 为空、返回值由宿主执行器负责 | 复核报告 N2 |
| 原生形状的数值字面量 | `1.0`、`1e2` 在内核的整数反序列化里被拒，解析器按 JavaScript 读法接受 | 原生形状拒绝浮点字面量与超出 u32 的 `after` 元素；浏览器形状不变 | 复核报告 N3 |
| `program` 的类型 | 浏览器传源文本（`run.mjs:537-544`），内核按编号识别程序 | 词汇里是不透明字符串，由执行器解析 | `entries.rs:27-39` |
| 每轮条数 | 浏览器 32 条（`run.mjs:249,622`），内核 128 条（`tools.rs:13`） | 128 条 | 任务简报“公共规则” |
| 同一次输入里的格式错误 | 内核把该次输入及本轮未派发的调用全部作废（`tools.rs:701,799`）；浏览器已派发的前缀照常执行（`stream.mjs:86-124`） | 已封口的命令仍是意图，随错误一起返回；已返回的意图由执行器在中止时决定是否作废 | `DESIGN.md:337` |
| `define` | 浏览器形状有发布宏的 `define`，词汇表只有 `Macro` | 新增 `Define` 意图 | `run.mjs:545-559` |
| `wait` 的毫秒数 | 浏览器 `wait` 带 1–3000 毫秒（`run.mjs:242`）；词汇表的 `Wait` 是屏障 | 校验毫秒范围，意图不带时长 | 任务简报词汇表 |

## 10. 证据位置

- 内核原生形状与流式规则：`kernel/src/tools.rs` 的 `tool_chunk`、`symbol_delta`、`compact_delta`、`enqueue`。
- 浏览器形状：`browser/run.mjs` 的 `validate`、`lineAction`、`apply`、`flight`；`browser/stream.mjs` 的 `decoder`。
- 相关设计见 [请求组装](REQUEST-ASSEMBLY.md) 和 [流式执行](STREAM-DRAIN.md)。
