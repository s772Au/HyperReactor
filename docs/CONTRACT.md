# Trigger 契约字段表

本文件由 `kernel/src/contract` 的字段注册表生成，不要手改。

- 生成：在 `kernel` 目录运行 `HR_CONTRACT_DOC_WRITE=1 cargo test --offline --all-features --test contract_doc`
- 核对：`cargo test --offline --all-features --test contract_doc`（仓库里的本文件与生成结果逐字节比较）
- 字段树以 `docs/ARCHITECTURE.md` 第 3 节为准；第 7、8 节由权限存储与 tg 语法生成。

## 1. 字段表

共 103 个叶子字段。路径里的 `[*]` 表示数组的任意下标。

| 路径 | 类型 | 默认值 | 变更类别 | 预算影响 | 权限动词 | 说明 | 校验规则 | 来源 |
|---|---|---|---|---|---|---|---|---|
| `identity.id` | name | `""`（创建时由运行时分配） | runtime | none | read | 实例标识；首代 T1，槽位复用后 T1.2，旧编号不指向新实例 | 空串，或 `T<正整数>` / `T<正整数>.<正整数>`；至多 128 字节 | 助手提议 A119 L4102 |
| `identity.ring` | enum(system\|supervisor\|reactor) | `"reactor"`（tg 新建的实例默认 Ring 2（A119 L4102）） | new_generation | none | read, write | 管理上限，与思考强度、时延目标相互独立 | 取值 system \| supervisor \| reactor；只能在创建、复制或受权的 reincarnate 时给出 | 用户原话 U036 L2549 |
| `identity.owner` | name | `""`（空串表示宿主） | new_generation | none | read, write | 创建者 | 不含空白与控制字符，至多 128 字节；只能在创建、复制或受权的 reincarnate 时给出 | 早期提议 P776 |
| `identity.scope` | enum(shared\|private) | `"shared"` | new_generation | none | read, write | shared 按授权管理；private 仅创建者或 Ring 0 可管理，仍需相应权限 | 取值 shared \| private；只能在创建、复制或受权的 reincarnate 时给出 | 早期提议 P778 |
| `identity.group` | name | `null`（不属于任何组） | hot | none | read, write | 组标识，用于成组启停 | null，或非空、不含空白且至多 128 字节的字符串 | 早期提议 P779 |
| `identity.labels` | name[] | `[]` | hot | none | read, write | 自由标签，供面板筛选与检索 | 至多 32 个；每个标签非空、不含空白、至多 128 字节；不重复 | 实现需要：ARCHITECTURE.md §3 列出 labels，用于面板筛选与检索；原始材料未规定（scout-thread-trigger §3） |
| `source.kind` | enum(once\|periodic\|condition\|signal\|external\|frame_change) | `"once"`（实现需要：默认取一次性定时，创建时须给出 at_ms 或改为其他类型） | drain | re_admit | read, write | 何时启动一轮；与执行目标独立选择；改动在在途轮次排空后生效 | 取值 once \| periodic \| condition \| signal \| external \| frame_change | 助手提议 A039 L1002 |
| `source.at_ms` | uint | `null` | hot | none | read, write | 一次性定时的绝对时刻 | kind=once 时必填（绝对单调毫秒）；其他类型必须为 null | 助手提议 DESIGN.md:122 |
| `source.first_ms` | uint | `null`（null 表示创建后一个周期（DESIGN.md:429）） | hot | re_admit | read, write | 周期来源的首轮时刻（绝对单调毫秒） | kind=periodic 时可为 null；其他类型必须为 null | 助手提议 DESIGN.md:429 |
| `source.period_ms` | uint | `null` | hot | re_admit | read, write；别名 ms | 周期长度 | kind=periodic 时必填且 ≥ 1；其他类型必须为 null | 助手提议 A119 L4102 |
| `source.jitter_ms` | uint | `null` | hot | re_admit | read, write | 每次发射时刻的随机抖动上限 | kind=periodic 时可为 null，给出时必须小于 period_ms；其他类型必须为 null | 实现需要：ARCHITECTURE.md §3 列出 jitter_ms；原始材料未规定，约束为小于周期以免相邻时隙重叠 |
| `source.condition.ref` | name | `""` | hot | none | read, write | 条件来源：其他 Trigger 的信号或消息、本地程序的信号、SQL 结果变化 | kind=condition 时对象必填且非空、不含空白、至多 128 字节；其他类型该对象必须为 null | 用户原话 U018 L692 |
| `source.condition.edge` | enum(rising\|falling\|both) | `"rising"` | hot | none | read, write | 条件取值变化中的哪一边触发 | 取值 rising \| falling \| both | 助手提议 DESIGN.md:124 |
| `source.condition.cooldown_ms` | uint | `0` | hot | none | read, write | 两次条件触发之间的最短间隔 | ≥ 0 | 助手提议 DESIGN.md:124 |
| `source.signal.name` | name | `""` | hot | none | read, write | 订阅的具名信号 | kind=signal 时对象必填且非空、不含空白、至多 128 字节；其他类型该对象必须为 null | 助手提议 A119 L4102 |
| `source.external.channel` | name | `""` | hot | none | read, write | 外部事件通道名 | kind=external 时对象必填且非空、不含空白、至多 128 字节；其他类型该对象必须为 null | 助手提议 A039 L1002 |
| `source.frame_change.feed` | uint | `0` | hot | none | read, write | 本地变化 watcher 监视的本 Trigger 采集 Feed | kind=frame_change 时 source.frame_change 对象必填；feed 必须引用本 Trigger capture.feeds 中存在的 id 且不能为 0；其他类型该对象必须为 null | 实现需要：P07/G-18：不固定发送频率，由本地视觉变化决定是否叫醒模型 |
| `source.frame_change.settle_ms` | uint | `150` | hot | none | read, write | 变化后连续稳定多久才发出一次 settled 唤醒 | kind=frame_change 时 0..=5000；0 表示无稳态延迟（仅显式实时/测试）；其他类型该对象必须为 null | 实现需要：P07/G-18：稳态窗；默认与阈值为实现策略，不作为用户契约固定值 |
| `source.frame_change.max_wait_ms` | uint | `600` | hot | none | read, write | 连续动画的最大等待上限 | kind=frame_change 时 1..=10000；持续变化超过该时长强制发出一次 forced 唤醒；其他类型该对象必须为 null | 实现需要：P07/G-18：持续动画在 max_wait 时 forced 一次，避免无限等稳态 |
| `source.frame_change.cooldown_ms` | uint | `100` | hot | none | read, write | 相邻唤醒的最小冷却时间 | kind=frame_change 时 0..=60000；两次唤醒之间的最小间隔，冷却中的变化合并延后不丢失；其他类型该对象必须为 null | 实现需要：P07/G-18：冷却内的变化有界合并且不丢 |
| `source.frame_change.noise_filter` | enum(off\|standard\|strict) | `"standard"` | hot | none | read, write | 本地变化噪声过滤档位；具体阈值/算法版本是宿主实现策略，不是用户契约定值 | 取值 off \| standard \| strict；kind=frame_change 时默认 standard；其他类型该对象必须为 null | 实现需要：P07/G-18：噪声过滤与鼠标/动画误报抑制；三档是设计推荐枚举 |
| `source.call_only` | bool | `null` | hot | none | read, write | 仅供调用：具名广播在匹配阶段跳过该端点，不记 fire、不占配额，只接受按句柄的调用 | 仅 kind=signal 时可为 true；为 true 时 source.signal.name 必须是 `*`；其他类型必须为 null 或 false | 实现需要：审计 F3：普通广播不得启动仅供调用的函数；扣配额之前排除非调用消息 |
| `schedule.priority` | uint | `1` | hot | none | read, write | 同级按到期时间；数值大者先发射 | 0–255 | 早期提议 P780 |
| `schedule.missed` | enum(skip\|coalesce\|catch_up) | `"skip"` | hot | re_admit | read, write | 周期错过时隙时的处理 | 取值 skip \| coalesce \| catch_up | 助手提议 DESIGN.md:124 |
| `schedule.max_inflight` | uint | `null`（null 表示默认：周期模型 Trigger 为 4，其余为 1（ARCHITECTURE.md §5）） | hot | none | read, write | 同一 Trigger 的在途轮次上限 | 给出时 ≥ 1 | 实现需要：ARCHITECTURE.md §5 给出默认值（周期模型 4，其余 1）；原始材料未规定 |
| `schedule.max_catch_up` | uint | `null` | hot | re_admit | read, write | catch_up 最多补的轮数 | missed=catch_up 时必填且 ≥ 1；其他取值必须为 null | 实现需要：ARCHITECTURE.md §5 的 catch_up 上限；原始材料未规定 |
| `limits.max_fires` | uint | `null`（可省略；须与 expires_at_us 至少给一个） | hot | re_admit | read, write | 最大轮数，耗尽即结束；续订不增加 | 给出时 ≥ 1；kind=once 时只能为 null 或 1；与 expires_at_us 至少给一个 | 助手提议 A119 L4102 |
| `limits.expires_at_us` | uint | `null`（可省略；须与 max_fires 至少给一个） | hot | none | read, write | 绝对到期时刻；暂停期间继续计时 | 给出时 ≥ 1（绝对单调微秒）；与 max_fires 至少给一个 | 助手提议 DESIGN.md:54 |
| `limits.budget.rpm_class` | enum(shared\|reserved\|voice) | `"shared"` | drain | re_admit | read, write | 模型额度池：周期预留、共享剩余、语音独立预留 | 模型 + 周期必须 reserved；模型 + 其他来源必须 shared；程序与宏目标必须 shared；voice 要求模型 + external | 用户原话 U050 L3441 |
| `limits.budget.burst` | uint | `null` | drain | re_admit | read, write | 临时提额（额外 RPM） | 给出时 ≥ 1；仅模型目标；rpm_class=voice 时必须为 null | 用户原话 U050 L3441 |
| `limits.budget.burst_ttl_ms` | uint | `null` | drain | re_admit | read, write | 临时提额的期限（毫秒），到期收回 | 给出时 ≥ 1；burst 为 null 时必须为 null；burst 的约束同样适用 | 实现需要：U050 L3441 临时提额绑定 Trigger、额度、TTL，内核 grant_burst(h, extra, until_us) 带到期时刻（kernel/src/admission/kernel.rs:223） |
| `target.kind` | enum(llm\|program\|macro) | `"llm"` | drain | re_admit | read, write；别名 tg | 一轮执行什么；改动在在途轮次排空后生效 | 取值 llm \| program \| macro | 用户原话 U020 L839 |
| `target.program.id` | uint | `0` | drain | none | read, write；别名 tg | 程序（编译版本）标识，由可信宿主映射 | kind=program 时对象必填且 ≥ 1（u64::MAX 为内核程序）；其他类型该对象必须为 null | 助手提议 DESIGN.md:122 |
| `target.program.version` | uint | `null`（null 表示宿主当前版本） | drain | none | read, write；别名 tg | 固定版本；热切换由宿主执行 | 给出时 ≥ 1 | 助手提议 A045 L1359 |
| `target.program.function` | name | `""` | drain | none | read, write；别名 tg | 具名函数入口，如 predict | kind=program 时必填，只含字母、数字、下划线，至多 128 字节 | 用户原话 U026 L1583 |
| `target.policy` | enum(inherit\|latest\|ordered\|parallel\|exclusive) | `"inherit"`（旧 Trigger 的 policy 为 None 即继承程序默认） | drain | none | read, write；别名 tg | 同一程序被多个 Trigger 指向时的事件排队策略 | kind≠program 时必须 inherit | 用户原话 U022 L1009 |
| `target.exclusive_instance` | bool | `false` | drain | none | read, write；别名 tg | 需要可被操作系统强制终止的独占执行实例 | 为 true 时要求 kind=program 且不是内核程序 | 助手提议 A050 L1576 |
| `target.macro.id` | uint | `0` | drain | none | read, write；别名 tg | 宏标识 | kind=macro 时对象必填且 ≥ 1；其他类型该对象必须为 null | 用户原话 U060 L4517 |
| `target.macro.version` | uint | `null`（null 表示宿主当前版本） | drain | none | read, write；别名 tg | 宏的固定版本，配合版本化授权 | 给出时 ≥ 1 | 助手提议 A130 L4658 |
| `inference.model` | name | `null`（null 表示宿主默认模型） | hot | none | read, write | 模型名 | 仅模型目标可设；给出时非空、不含空白、至多 128 字节 | 助手提议 A109 L3631 |
| `inference.provider` | name | `null`（null 表示宿主默认供应端） | hot | none | read, write | 供应端（官方或第三方） | 仅模型目标可设；给出时非空、不含空白、至多 128 字节 | 实现需要：ARCHITECTURE.md §3 列出；原始材料未规定 Trigger 级供应端字段（scout-thread-trigger §1.3） |
| `inference.effort` | enum(none\|low\|medium\|high\|xhigh\|max) | `"none"`（现有 Profile 默认 none（DESIGN.md:103）） | hot | none | read, write；别名 effort | 思考强度 | 仅模型目标；非模型目标必须保持默认 | 用户原话 U018 L692 |
| `inference.protocol` | enum(functions\|compact\|symbols) | `"functions"`（现有 Profile 默认 functions（DESIGN.md:103）） | immutable | none | read | 输出协议；与绑定的不可变前缀、配方、菜单和解析器同源，`set` 拒绝并保持原实例不变；换协议需 `copy`/`new` 等相容替换绑定到协议匹配的前缀 | 仅模型目标；非模型目标必须保持默认；已绑定实例不可原位改协议（immutable） | 用户原话 U040 L2855 |
| `inference.max_output` | uint | `null`（null 表示供应端默认） | hot | none | read, write | 单轮最大输出 Token | 仅模型目标；给出时 ≥ 1 | 实现需要：ARCHITECTURE.md §3 与 §8 的 ModelRequest.max_output；原始材料未规定 |
| `inference.target_ttfa_ms` | uint | `null`（不设时延目标） | hot | none | read, write | 目标 TTFA（毫秒），软调度目标：优先按 opportunity→首次被接受动作计量；不取消合法动作、不放宽 validity/权限/准入 | 仅模型目标；给出时 ≥ 1 | 助手提议 A033 L832 |
| `inference.tool_search` | enum(off\|on) | `"off"`（Ring 2 默认不配置，Ring 1 默认关闭（DESIGN.md:359–360）） | hot | none | read, write | 是否允许供应端的工具搜索（设计默认值，不是执行限制） | 仅模型目标；on 要求 protocol=functions 且 input.tools.core=true | 用户原话 U042 L3096 |
| `context.anchor` | name | `"base"`（实现需要：宿主创建的根 Trigger 也用 base 指向根检查点） | hot | none | read, write；别名 ctx | 不可变前缀的引用：本轮起点、本轮提交后、指定 Trigger 的当前前缀或显式节点 | `base`、`self`、`T<正整数>[.<正整数>]`、`C<数字>` 或 `node:<非空>`；至多 128 字节 | 用户原话 U058 L4109 |
| `context.follow` | bool | `true` | hot | none | read, write；别名 ctx | 后续轮沿最近提交的分支推进（真）或从同一初始前缀分叉（假） | 布尔值 | 实现需要：沿用浏览器宿主 Route.follow（kernel/src/browser.rs:52）；原始材料未规定（scout-thread-trigger §1.6） |
| `context.rewind_after` | uint | `null` | hot | none | read, write；别名 ctx | 按提交次数回溯到锚点 | 给出时 1–100 | 实现需要：沿用浏览器宿主 Route.rewind_after 及其 1–100 范围（kernel/src/browser.rs:145、240）；原始材料未规定 |
| `context.rewind_gate.tokens` | uint | `null` | hot | none | read, write；别名 ctx | 按累计 Token 门禁回溯 | 给出时 ≥ 1；三个门禁至多给一个 | 用户原话 U052 L3626 |
| `context.rewind_gate.bytes` | uint | `null` | hot | none | read, write；别名 ctx | 按累计字节门禁回溯 | 给出时 ≥ 1；三个门禁至多给一个 | 用户原话 U052 L3626 |
| `context.rewind_gate.turns` | uint | `null` | hot | none | read, write；别名 ctx | 按累计轮数门禁回溯 | 给出时 ≥ 1；三个门禁至多给一个 | 用户原话 U052 L3626 |
| `context.edit` | edit[] | `[]` | drain | none | read, write；别名 ctx | 生成下一前缀前施加的上下文编辑 | 至多 64 项；每项为 `{"Keep":n}`、`{"Delete":n}` 或 `{"Edit":[n,文本]}`，n ≥ 1；文本至多 65536 字节 | 用户原话 U062 L4665 |
| `input.blocks[*].kind` | enum(text\|image\|video\|audio\|timing\|tools\|program\|receipts\|sql) | `"text"` | drain | none | read, write | 注入块的类型 | 取值 text \| image \| video \| audio \| timing \| tools \| program \| receipts \| sql；blocks 至多 32 个；启用的 image/video 块显式引用同一 capture feed 时 kind 必须一致（不得同时有 image 与 video） | 用户原话 U038 L2666 |
| `input.blocks[*].text` | string | `""` | hot | none | read, write；别名 text | 注入文本：指令、消息、Agent 通信、动作回执 | 仅 kind=text 可非空；至多 65536 字节 | 用户原话 U054 L3638 |
| `input.blocks[*].source` | name | `null` | drain | none | read, write | 提供该块的 Feed 或程序 | image \| video：feed:<id> 且存在于 capture.feeds；audio：program:<id>.<name>；program：program:<id>.<name> 或已存在的 feed:<id>；sql：sql:<name>；receipts：receipts；program \| sql \| receipts 也可取 signal（当前轮次的信号负载，仅 source.kind 为 signal 或 external 时）；text \| timing \| tools 必须为 null；至多 128 字节 | 助手提议 A087 L2848 |
| `input.blocks[*].params` | object | `{}` | drain | none | read, write | 块类型的附加参数 | JSON 对象；其中的字符串至多 65536 字节 | 实现需要：ARCHITECTURE.md §3 列出；各块类型的附加参数，原始材料未规定 |
| `input.blocks[*].preroll_ms` | uint | `0`（CaptureSpec 默认 0（P771）） | drain | none | read, write | 触发前提前准备该块的时间 | 0–10000；有来源的块才可大于 0 | 用户原话 U038 L2666 |
| `input.blocks[*].sample_at` | enum(event\|latest\|history\|reference) | `"latest"`（实现需要：现有 Feed 在组装请求时取最新可用数据） | drain | none | read, write | 该输入的采样时机 | 取值 event \| latest \| history \| reference；无来源的块必须为 latest | 助手提议 A082 L2659 |
| `input.blocks[*].max_age_ms` | uint | `null` | drain | none | read, write | 该输入的最大有效年龄 | 给出时 ≥ 1；无来源的块必须为 null | 助手提议 A082 L2659 |
| `input.blocks[*].enabled` | bool | `true` | hot | none | read, write | 是否注入该块 | 布尔值 | 实现需要：ARCHITECTURE.md §3 列出；关闭某个注入块，原始材料未规定 |
| `input.tools.core` | bool | `true` | drain | none | read, write；别名 tools | 是否携带开头公有的核心工具 | 布尔值 | 用户原话 U040 L2855 |
| `input.tools.tail` | name[] | `[]` | drain | none | read, write；别名 tools | 本 Trigger 注入的尾部工具 | 至多 64 个；每个名称非空、不含空白、至多 128 字节；不重复 | 用户原话 U038 L2666 |
| `capture.feeds[*].id` | uint | `0` | drain | none | read, write；别名 capture | Feed 标识 | 同一 Trigger 内不重复；feeds 至多 8 个；不得等于 4294967294（与 CAPTURE_FEED_ID_OFFSET 组合后映射到保留的 view Feed 内部 id，始终拒绝）；view.enabled=true 时也不得等于 2147483646（精确保留 id） | 实现需要：沿用 prompt::Feed.id（kernel/src/prompt.rs:126）；原始材料未规定 |
| `capture.feeds[*].roi.x` | int | `0`（roi 为 null 时不适用） | drain | none | read, write；别名 capture | ROI 左上角 X（物理像素，可为负） | x + (w − 1) ≤ 2147483647 | 用户原话 U018 L692 |
| `capture.feeds[*].roi.y` | int | `0`（roi 为 null 时不适用） | drain | none | read, write；别名 capture | ROI 左上角 Y（物理像素，可为负） | y + (h − 1) ≤ 2147483647 | 用户原话 U018 L692 |
| `capture.feeds[*].roi.w` | uint | `0`（roi 为 null 时不适用） | drain | none | read, write；别名 capture | ROI 宽（物理像素） | ≥ 1 | 用户原话 U018 L692 |
| `capture.feeds[*].roi.h` | uint | `0`（roi 为 null 时不适用） | drain | none | read, write；别名 capture | ROI 高（物理像素） | ≥ 1 | 用户原话 U018 L692 |
| `capture.feeds[*].scale` | enum(css\|device) | `"device"` | drain | none | read, write；别名 capture | 坐标与像素空间 | 取值 css \| device | 用户原话 U018 L692 |
| `capture.feeds[*].window.latest.count` | uint | `2`（浏览器宿主默认 2 帧（browser/run.mjs:295）） | drain | none | read, write；别名 capture | 取最近若干帧 | 1–8 | 实现需要：沿用浏览器宿主默认 2 帧（browser/run.mjs:295）与 1–8 范围（kernel/src/browser.rs:237）；原始材料未规定 |
| `capture.feeds[*].window.latest.max_age_ms` | uint | `1000`（浏览器预卷队列取最近 1 秒内的帧） | drain | none | read, write；别名 capture | 最近帧的最大年龄 | ≥ 1 | 实现需要：沿用浏览器预卷队列每轮取最近 1 秒内的帧（commands.md 行11824）；原始材料未规定 |
| `capture.feeds[*].window.at_ms` | int | `null` | drain | none | read, write；别名 capture | 取某一时刻的帧；负数表示触发时刻之前 | 给出时与 latest、range_ms、preroll_ms 互斥 | 用户原话 U090 L7568 |
| `capture.feeds[*].window.range_ms` | int[2] | `null` | drain | none | read, write；别名 capture | 取时间区间内的帧 | [a, b] 且 a < b；与 latest、at_ms、preroll_ms 互斥 | 用户原话 U090 L7568 |
| `capture.feeds[*].window.fps` | float | `null` | drain | none | read, write；别名 capture | 区间或预卷窗口内的取样帧率 | 0.1–120；range_ms 与 preroll_ms 模式必填，latest 与 at_ms 模式必须为 null | 用户原话 U090 L7568 |
| `capture.feeds[*].window.preroll_ms` | uint | `null` | drain | none | read, write；别名 capture | 取触发前这段时间内的帧 | 给出时 ≥ 1；与 latest、at_ms、range_ms 互斥 | 用户原话 U038 L2666 |
| `capture.feeds[*].formats` | name[] | `["raw"]`（实现需要：默认只取原图） | drain | none | read, write；别名 capture | 视频转图像编码，可多选并发 | 非空、不重复、至多 9 个，每个名称至多 128 字节；取值 raw \| flow \| rgb \| rank \| slit \| boxes \| glyph \| trail \| grid | 用户原话 U090 L7568 |
| `capture.feeds[*].quality` | uint | `90`（浏览器宿主默认 90（browser/run.mjs:155）） | drain | none | read, write；别名 capture | 编码质量 | 20–100 | 实现需要：沿用浏览器宿主默认 90 与 20–100 范围（browser/run.mjs:155、browser/timeline.mjs:12）；原始材料未规定 |
| `capture.feeds[*].detail` | enum(low\|high) | `"high"` | drain | none | read, write；别名 capture | 供应端图像细节等级 | 取值 low \| high | 早期提议 P770 |
| `capture.feeds[*].max_frames` | uint | `64`（媒体草稿单次渲染上限 64 帧） | drain | none | read, write；别名 capture | 该 Feed 单轮最多交付的帧数 | ≥ 1 | 实现需要：沿用媒体草稿单次渲染上限 64 帧（kernel/src/browser/media.rs:265）；原始材料未规定 |
| `capture.feeds[*].max_bytes` | uint | `201326592`（媒体草稿 192 MiB 上限） | drain | none | read, write；别名 capture | 该 Feed 单轮最多交付的解码像素字节数 | ≥ 1 | 实现需要：沿用媒体草稿 192 MiB 上限（kernel/src/browser/media.rs:276）；原始材料未规定 |
| `capture.budget.max_images` | uint | `null`（默认不设上限） | drain | none | read, write；别名 capture | 单轮图像总数上限 | 给出时 ≥ 1 | 实现需要：ARCHITECTURE.md §3 列出；原始材料未规定，默认不设上限，由宿主裁决 |
| `capture.budget.max_bytes` | uint | `null`（默认不设上限） | drain | none | read, write；别名 capture | 单轮图像总字节上限 | 给出时 ≥ 1 | 实现需要：ARCHITECTURE.md §3 列出；原始材料未规定，默认不设上限，由宿主裁决 |
| `capture.budget.max_tokens` | uint | `null`（默认不设上限，由宿主按供应端规则裁决） | drain | none | read, write；别名 capture | 单轮视觉 Token 上限 | 给出时 ≥ 1 | 早期提议 P104 |
| `view.enabled` | bool | `false`（默认关闭：未显式启用的 Trigger 不提供 view 工具） | hot | none | read, write | 是否向本 Trigger 的模型轮提供 `view` 主动观察工具（只作用于自身、下一次实际模型请求） | 布尔值；仅模型目标可用 | 实现需要：G-17 P0：模型主动观察必须由正式配置显式启用，默认不扩大能力面（W-P875、W-P917-925、U090） |
| `view.modes` | name[] | `[]`（空表示全部内置预设） | hot | none | read, write | 允许的视角/帧结构预设 | 至多 5 个、不重复；取值 wide \| roi \| flow \| burst_rgb \| burst_grid | 实现需要：G-17：预设名称与数量由实现确定（W-P875）；preset 固定 format 与所需窗口 |
| `view.max_fps` | float | `30.0` | hot | none | read, write | view 的 range/preroll 取样帧率上限 | 0.1–120 | 实现需要：G-17：帧率必须有界；沿用 capture.feeds.window.fps 的 0.1–120 范围 |
| `view.max_window_ms` | uint | `2000` | hot | none | read, write | view 的单次时间窗、最大帧龄与预卷时长上限（毫秒） | 1–10000 | 实现需要：G-17：时间窗必须有界；默认 2 秒覆盖 1 Hz 模型轮所需感知窗 |
| `view.max_ttl_ms` | uint | `5000`（ttl_ms 省略时也取该值） | hot | none | read, write | 预约视角的存活期上限（毫秒）；到期自动退回默认配方并审计 | 1–60000 | 实现需要：G-20：临时视角 TTL 自动衰减；默认 5 秒内至少覆盖一个 1 Hz 周期槽 |
| `view.max_ttl_turns` | uint | `2` | hot | none | read, write | ttl_turns 可预约的最多实际模型轮数 | 1–8 | 实现需要：G-20：预约次数有界；默认单次预约可用 1 轮，最多声明到本上限 |
| `view.max_pure_rounds` | uint | `2` | hot | none | read, write | 连续纯 view 观察轮上限；超限拒绝新的 view，直到本轮出现动作 | 1–8 | 实现需要：G-20 连续纯切镜熔断：沿用原始设计“连续纯 view 回合最多 2 次”（W-P623） |
| `output.actions` | name[] | `[]`（空表示未声明（不限制）） | hot | none | read, write | 本轮允许输出的动作白名单 | 空表示未声明；至多 64 个；每个名称非空、不含空白、至多 128 字节；不重复 | 助手提议 A087 L2848 |
| `output.macros` | name[] | `[]`（空表示未声明（不限制）） | hot | none | read, write | 本轮允许调用的宏白名单 | 空表示未声明；至多 64 个；每个名称非空、不含空白、至多 128 字节；不重复 | 用户原话 U060 L4517 |
| `output.lifecycle` | name[] | `[]`（空表示未声明（不限制）） | hot | none | read, write | 本轮允许输出的生命周期动词 | 空表示未声明；至多 64 个；每个动词至多 128 字节；取值 fire \| renew \| pause \| resume \| stop \| delete \| copy \| new，不重复 | 助手提议 A087 L2848 |
| `output.free_text` | bool | `true`（实现需要：现有解析不拒绝自由文本） | hot | none | read, write | 是否允许协议之外的自然语言文本 | 布尔值 | 助手提议 A087 L2848 |
| `output.max_actions` | uint | `128`（内核每轮动作上限 128（kernel/src/tools.rs:13）） | hot | none | read, write | 单轮最多派发的动作数 | ≥ 1 | 实现需要：沿用内核每轮动作上限 128（kernel/src/tools.rs:13）；原始材料未规定 |
| `validity.max_age_ms` | uint | `null`（未声明即全部保留（A099 L3305）） | drain | none | read, write；别名 fresh | 硬截止 `action_start <= anchor + max_age_ms`；`anchor=min(opportunity_us, 本轮实际使用观测的最早时间戳)`。periodic 的 opportunity 是计划 due，事件轮是到达时刻；无观测用 opportunity。准入/装配/排队时间都消耗它，不能借 target 续命 | 给出时 ≥ 1 | 用户原话 U046 L3186 |
| `validity.skip_after_newer_success` | bool | `false` | drain | none | read, write；别名 fresh | 更新轮成功操作冲突资源后跳过旧动作 | 布尔值 | 助手提议 A099 L3305 |
| `validity.guards[*].kind` | enum(builtin\|program) | `"builtin"` | drain | none | read, write；别名 fresh | 最终验证的类型 | 取值 builtin \| program；guards 至多 16 个 | 用户原话 U048 L3312 |
| `validity.guards[*].entry` | name | `"*"`（实现需要：默认绑定全部入口） | drain | none | read, write；别名 fresh | 最终验证绑定的动作入口 | `*`（全部入口）或内核动作入口名，如 click、move、speak；至多 128 字节 | 实现需要：内核 set_guard(h, method, …) 按动作入口绑定（kernel/src/tools/guarded.rs:44），契约需要指明入口 |
| `validity.guards[*].params` | object | `{}` | drain | none | read, write；别名 fresh | 最终验证的参数 | builtin：只含 `foreground_window: "unchanged"` 或 `target_visible: true`；program：只含 `program: "P<十进制修订号>.<函数>"`（规范编码必须带大写 P，不接受裸数字或 P.函数；CONTRACT 占位符 `<程序>.<函数>` 即此编码），名称至多 128 字节；其中的字符串至多 65536 字节 | 助手提议 A099 L3305 |
| `lifecycle.enabled` | bool | `true` | hot | none | read, write | 是否允许新的发射；暂停保留相位与额度 | 布尔值 | 早期提议 P792 |
| `lifecycle.renew_mode` | enum(explicit\|auto\|once) | `"explicit"` | hot | none | read, write | 正常完成后的续订方式 | 取值 explicit \| auto \| once | 助手提议 A126 L4510 |
| `lifecycle.grace` | bool | `false` | immutable | none | read | 常驻确认：来源事件启动的每轮仍是确认轮并需显式续订，但照普通轮计一次 fire；仅静默后一次 Event::Grace 确认免 fire | 布尔值；创建后不可改 | 用户原话 U006 L190 |

## 2. 列的含义

变更类别：

- `immutable`：创建后不可改。
- `new_generation`：改动即新代际，旧引用失效；`set` 增量不接受并返回专门的拒绝原因，只能在创建、复制或受权的 `reincarnate` 时给出。
- `drain`：在途轮次保留配置快照，排空后生效。
- `hot`：对后续轮次立即生效。
- `runtime`：不可编辑，只能观察。

预算影响：

- `none`：不需要重新准入。
- `re_admit`：改动后需要重新准入（周期、次数、来源类型、目标类型、额度）。

权限动词：读 `read`、写 `write`，作用于路径前缀，前缀覆盖子路径。`immutable` 与 `runtime` 字段只有 `read`。

来源：

- U 编号对应最初的使用需求。
- A 编号和 DESIGN.md 行号对应早期设计提议。
- P 编号对应早期方案。这些历史编号用于追溯，公开版不含原始讨论。
- 实现需要：写明理由。

## 3. 权限别名

| 别名 | 覆盖前缀 | 动词 |
|---|---|---|
| `text` | `input.blocks[*].text` | write |
| `ms` | `source.period_ms` | write |
| `effort` | `inference.effort` | write |
| `capture` | `capture` | write |
| `tools` | `input.tools` | write |
| `tg` | `target` | write |
| `ctx` | `context` | write |
| `fresh` | `validity` | write |

## 4. 增量语义

- 增量是嵌套 JSON，用字段树自己的名字；对象逐层展开，结构体数组按下标定位（第 0 项对应下标 0）。
- 每个 JSON 叶子解析成规范路径，例如 `input.blocks[0].text`、`capture.feeds[1].formats`。
- 可选叶子（默认值为 `null`）和可选对象写 `null` 表示清空；非可选字段与数组元素的 `null` 仍然拒绝。
- 数组位置写 `{"$remove": [下标...]}` 删除元素：下标按删除前的数组计，可多个，按降序删除；同一条增量里其他数组的下标定位先合并，再执行删除。删除不存在的下标、重复下标、`$remove` 与普通键混写都整条拒绝。
- 下标超出当前长度的元素表示追加，新元素未给出的叶子取注册表默认值。
- 增量有界：序列化后至多 256 KiB，点名的叶子至多 2048 个，下标最多超出当前数组长度 8 个，列表长度上限（见字段表）同样在展开前检查；超限在展开前拒绝。
- 未知字段、非可选字段的 `null`、类型不符、变更类别为 `immutable` / `new_generation` / `runtime` 的字段，任一出现即整条拒绝，原配置不变。
- 编辑后的整棵树按 `validate` 校验，任一条规则不满足即整条拒绝。
- 返回值列出增量点名的每个叶子的前后值；追加的元素列出全部叶子；物化可选对象时，同一对象里未点名的兄弟叶子也列入差异；被清空或被删除的叶子 `after` 为 `null`，被删元素按删除前的下标记录。
- 没有任何叶子实际变化的增量（包括空增量）返回专门的拒绝 `NoChange`，不递增版本、不产生事件。
- **hot `limits.expires_at_us` 缩短。** 只改到期时刻的增量可以在仍晚于当前 `now` 时直接缩短到已排定的下一次定时 `due` 之前：它是合法的 hot 编辑，不重排/不重新准入该实例，运行时在到期时刻将其置为 `expired`，该 `due` 不再发射（也不会补发）。若增量同时改动 `source` 或 `schedule` 等决定发射时刻的叶子，仍按新的（或已经排定的）定时槽位落在到期时刻或之后拒绝 `NeverFires`；到期时刻不晚于 `now` 仍由 `validate` 拒绝；权限、预算与乐观版本检查不因这类 hot 编辑而绕过。`limits` 的其它 hot 叶子（例如降低 `limits.max_fires`）同样不重排/不按 `NeverFires` 拒绝，只更新边界；`re_admit` 字段仍按字段表重新准入。
- 顶层 `"v": N` 是乐观并发条件，由带版本的入口读取；纯函数 `apply_delta` 不认识 `v`。

## 5. 运行状态

只读，不在增量里。

| 字段 | 类型 | 含义 |
|---|---|---|
| `status` | enum(running\|paused\|pending_grace\|in_grace\|draining\|exhausted\|expired\|revoked) | 运行状态 |
| `fires` | uint | 已发射轮数 |
| `remaining_fires` | uint \| null | 剩余轮数；limits.max_fires 未设时为 null |
| `last_fire_us` | uint \| null | 最近一次发射的单调微秒时刻 |
| `next_due_us` | uint \| null | 下一次定时到期时刻；事件型来源为 null |
| `inflight` | uint | 在途轮次数 |
| `created_at_us` | uint | 创建时刻（单调微秒） |
| `updated_at_us` | uint | 最近一次状态或配置变更时刻（单调微秒） |
| `version` | uint | 当前配置版本号 |
| `generation` | uint | 实例代际：T1 为 1，T1.2 为 2 |
| `last_error` | string \| null | 最近一次错误说明 |

## 6. 变更事件

每个事件含操作者 `by`（`host` / `system` / `trigger`）、时间 `at_us`、版本 `version`、前后配置与逐叶子差异 `changes`。

| 事件 | 含义 |
|---|---|
| `created` | 实例创建，差异是整棵树 |
| `edited` | 一次成功的增量 |
| `retargeted` | 只改了 `context.anchor` 的增量 |
| `paused` | `lifecycle.enabled` 由 true 变为 false |
| `resumed` | `lifecycle.enabled` 由 false 变为 true |
| `stopped` | `stop Tn [fire\|all]`，备注记录范围 |
| `deleted` | `delete Tn`，撤销该代实例的全部运行权限并终止 |
| `expired` | 到达 `limits.expires_at_us` |
| `exhausted` | `limits.max_fires` 用尽 |
| `revoked` | note 为能力名列表时仅撤对应能力，fire 表示停发射，缺省表示内核终止实例 |

## 7. 权限模型

权限对象是（持有者，目标 Trigger，动词[:路径前缀]）。只有 `read` 与 `write` 带路径前缀，前缀覆盖子路径，没有前缀覆盖整棵配置树。实现见 `kernel/src/contract/perm.rs`。

### 7.1 三级权限

| 级别 | tg 写法 | 含义 | 谁可以授予 |
|---|---|---|---|
| `use` | `right` | 行使该权限 | 宿主，或持有同一目标与权限 manage 的 Trigger |
| `manage` | `@right` | 授予和收回自己发出的 use 授权；不含使用权 | 宿主，或持有同一目标与权限 manage_manage 的 Trigger |
| `manage_manage` | `@@right` | 授予和收回 manage 授权；不含 manage，也不含使用权 | 只能由宿主 |

三级相互独立：manage 不含 use，manage_manage 不含 manage。常用别名（`text`、`ms`、`effort`、`capture`、`tools`、`tg`、`ctx`、`fresh`）是 `write:<前缀>` 的简写，见第 3 节。

### 7.2 动词

| 动词 | 类别 | 路径前缀 | 含义 |
|---|---|---|---|
| `read` | 字段 | 可选 | 读取配置字段；无前缀表示整棵配置树 |
| `write` | 字段 | 可选 | 写入配置字段；前缀覆盖子路径 |
| `fire` | 生命周期 | 无 | 发射轮次；撤销即停止后续发射 |
| `renew` | 生命周期 | 无 | 续订自己，不增加次数和寿命 |
| `pause` | 生命周期 | 无 | 暂停新的发射，保留相位与额度 |
| `resume` | 生命周期 | 无 | 恢复新的发射 |
| `stop` | 生命周期 | 无 | 撤发射权，或彻底销毁 |
| `delete` | 生命周期 | 无 | 撤销该代实例的全部运行权限并终止 |
| `copy` | 生命周期 | 无 | 复制配置 |
| `new` | 生命周期 | 无 | 以该 Trigger 的前缀创建实例 |
| `reincarnate` | 生命周期 | 无 | 发起新代际：旧代际退役，新实例得新编号 |
| `hid` | 运行能力 | 无 | 物理键鼠操作 |
| `tts` | 运行能力 | 无 | 语音输出 |
| `hud` | 运行能力 | 无 | 屏幕输出 |
| `virtual` | 运行能力 | 无 | 虚拟通道操作 |
| `commit` | 运行能力 | 无 | 提交上下文 |
| `revoke` | 运行能力 | 无 | 撤销其他权限 |
| `signal` | 运行能力 | 无 | 发送信号 |
| `run` | 运行能力 | 无 | 执行程序 |
| `view` | 运行能力 | 无 | 读取画面 |
| `delegate_frame` | 运行能力 | 无 | 把帧委托给其他程序 |

### 7.3 授权规则

1. 签发者是宿主时建立根授权。签发者是 Trigger 时必须同时满足：持有者不是自己；Ring 方向允许（Ring 0 可管三层，Ring 1 可管 1 和 2，Ring 2 只能管 2）；持有同一目标与权限的上一级管理权（授予 use 需要 manage，授予 manage 需要 manage_manage）；不超过宿主为该（持有者，目标，权限）设的上限。
2. 每项授权只有一个上游。撤销一项授权使依赖它的全部下游授权同时失效；重新授权得到新编号，不复活旧授权。
3. Trigger 只能收回自己签发的授权，不能撤销宿主根授权；宿主可以收回任何授权。
4. Trigger 删除时，持有者或目标是它的授权全部失效。
5. 宿主为（持有者，目标，权限）设的上限只在签发时检查，宿主自己签发的根授权不受上限约束；更具体的路径前缀覆盖更宽的前缀。

### 7.4 视图

- `check` 返回第一条未撤销且前缀覆盖的 use 授权；`visible_fields` 按叶子逐项判断可读性。
- `list`、`who_can` 给出每项授权的签发者、是否根授权、上游链与签发时间。

## 8. tg 语法

命令行是空白分隔的记号，最后一个记号可以是 JSON 对象。解析只输出命令，不做副作用；实现见 `kernel/src/contract/tg.rs` 与 `kernel/src/contract/manage.rs`。

### 8.1 命令

| 命令 | 含义 |
|---|---|
| `+` | 续订来源 Trigger，不增加次数和寿命 |
| `Tn+` | 同上，显式写自己的编号 |
| `list` | 列出可见 Trigger 及自己的权限 |
| `get Tn [path]` | 查看配置与状态；无 read 权限的字段不显示 |
| `new <anchor> {json}` | anchor 为 base、self、Tn 或 C<id>；可指定 target |
| `copy Tn [{json}]` | 复制配置并附增量；不复制授权、在途状态、已消耗次数 |
| `set Tn {json}` | 只输出增量；可带 "v": N 作乐观并发条件；任一字段失败整条拒绝 |
| `pause Tn` | 阻止新的发射，保留相位与额度；Tn 可替换为 group:名称，逐个检查可见成员权限 |
| `resume Tn` | 恢复新的发射，亦支持 group:名称 |
| `delete Tn` | 撤销该代实例的全部运行权限并终止 |
| `stop Tn [fire\|all]` | fire（默认）只撤发射权；all 彻底销毁 |
| `sleep <delay_ms> [json]` | 仅 R0 与开启 management 的 R1：在本轮提交时于 now_ms+delay 创建以 self 为锚的一次性模型子代，并停止当前发射；delay 为 1..=3600000 的十进制毫秒 |
| `renew Tn` | 续订自己，不增加次数和寿命 |
| `extend Tn {json}` | 只改 limits，并重新准入 |
| `reincarnate Tn {json}` | 以当前配置产生新代际：旧代际退役，新实例得新编号；只有它能改身份字段 |
| `grant <who> <Tn> <verb[:path]> [@\|@@]` | 把权限授予另一个 Trigger |
| `revoke <who> <Tn> <verb[:path]> [@\|@@]` | 收回自己发出的授权，下游授权随之失效 |
| `revoke <Tn> <caps>` | 撤销该实例的内核能力位（逗号分隔），其余位保留；停发射用 stop |
| `perms [Tn]` | 自己的权限及其来源 |

- 增量用字段树自己的名字，不接受别名；`set`、`extend` 与 `reincarnate` 可带顶层 `"v": N`。
- `grant` 与 `revoke` 的级别写在权限之后的独立记号里：`@` 是 manage，`@@` 是 manage_manage，不写是 use。
- `new` 的锚点是 `base`、`self`、`Tn` 或 `C<id>`；`base`、`self`、`C<id>` 要求对本轮来源的 new 权，`self` 还要 commit 权。新实例沿用锚点 Trigger 的 limits。
- 新实例默认 Ring 2，只有对自身的基础运行权：`fire`、`renew`、`pause`、`resume`、`stop`、`new`、`commit`。创建者得到它对锚点（或被复制者）持有的 use 权，运行能力动词除外，不得到管理权；这些镜像由宿主签发，但上游是它在锚点上的那项授权，不超过它，也随它失效。`copy` 不复制授权、在途状态与已消耗次数。
- `reincarnate Tn {json}`：要求对 Tn 的 reincarnate 使用权，且调用者的 Ring 管得到 Tn 的 Ring；以 Tn 当前配置为底按创建规则应用增量，只有它能给出 `identity.ring` 与 `identity.scope`，其余写到的叶子仍需 write 授权；新实例的 Ring 不得高于调用者。新实例由宿主分配编号 `T<n>.<代际+1>`，并像 `new` / `copy` 一样经过宿主准入；旧代际退役。授权不继承：提到旧实例的授权全部失效，新实例只有对自身的基础运行权，以及创建者对旧实例 use 权的镜像（不含 manage，不含运行能力动词；被镜像的授权已随旧实例失效，所以这些是宿主根授权）。新代际的 owner 是调用者，补丁里写别的 owner 会被拒绝。任何拒绝都不改变旧实例。
- `stop Tn fire` 只产生撤 FIRE 的效果并把状态置为 revoked，不改权限存储：契约层的 fire 动词与内核权限位是两套模型，执行方以效果与状态为准。
- 权限先于存在：没有相应授权的调用者，无论目标 Trigger、锚点或授权是否存在，得到的都是同一个权限错误；只有有权者才看得到 not_found 与“他人签发”的区别。`perms Tn` 对没有授权的目标与不存在的目标给出相同的空结果。

### 8.2 Ring 暴露

| Ring | 默认暴露 | 宿主打开完整语法 |
|---|---|---|
| system（Ring 0） | `+ Tn+ list get new copy set pause resume delete stop sleep renew extend reincarnate grant revoke perms` | `+ Tn+ list get new copy set pause resume delete stop sleep renew extend reincarnate grant revoke perms` |
| supervisor（Ring 1） | `+ Tn+ list get set pause resume renew stop` | `+ Tn+ list get new copy set pause resume delete stop sleep renew extend reincarnate grant revoke perms` |
| reactor（Ring 2） | `+` | 不开放 |

暴露只决定哪些命令可以出现在命令行上，不授予任何权限；解析与执行两层都检查 Ring 策略，历史里见过完整语法也不能执行。Ring 2 在任何语法检查之前判定：除 `+` 与 `Tn+` 外的任何行，无论多长、多畸形，都是 ring 错误。

### 8.3 错误码

| 码 | 含义 |
|---|---|
| `syntax` | 命令行畸形：缺参数、多余记号、JSON 不闭合或转义错误 |
| `unknown_command` | 第一个词不是 tg 命令 |
| `ring` | 来源 Trigger 的 Ring 不暴露该命令，或 Ring 方向不允许 |
| `permission` | 没有有效授权，或试图给自己授权、撤销他人签发的授权 |
| `unknown_field` | 字段路径不在注册表里 |
| `immutable` | 字段不能由增量编辑：immutable、runtime 或 new_generation |
| `version_conflict` | 增量里的 `v` 与当前版本不符 |
| `budget` | 准入拒绝，或没有空闲槽位 |
| `not_found` | Trigger、锚点或授权不存在 |
| `invalid` | 其它拒绝：类型不符、非可选字段写 null、校验不通过、补丁为空、重复授权 |

### 8.4 回执与效果

- Functions 轮次得到 JSON 回执；Compact 与 Symbols 轮次得到不超过 160 个字符的极短文本。
- `list` 至多 16 行、每行至多 8 项权限，每项带签发者与是否根授权；`perms` 至多 24 项，带完整来源链；超出部分只给数量。
- `get` 只给出可读的叶子；不可读的叶子按路径排序后列在 `hidden` 里，至多 64 条，不给总数；运行状态整块可见需要对该目标有任意 read 授权。
- 归约器不碰内核，只给出待执行的效果：撤哪些权限位、注册哪个子 Trigger、暂停、恢复、退役、续订、重新准入、产生哪个新代际。
