# HyperReactor 架构约定

## 0. 从一次事件读懂系统

从 [hr-host](../kernel/src/bin/hr-host.rs) 进入 [Host](../kernel/src/host/mod.rs)。宿主获得输入并推进时钟，内核决定当前哪些 Trigger 能获得轮次。程序可以直接处理事件，模型任务先组装输入，再从流中取出可执行操作。权限、场景和预算在提交效果前重新检查。设备回执与提交记录说明实际发生了什么。

本页保留早期架构约定及其章节号，供查询设计理由。字段表以 [CONTRACT.md](CONTRACT.md) 及其生成器为准，当前运行入口见 [HOST.md](HOST.md)。部分旧模块名、历史任务编号和兼容接口仅用于追溯。

## 1. 不变量

| # | 不变量 | 含义 |
|---|---|---|
| I1 | 契约唯一 | Trigger 的配置、运行状态、权限只在 `kernel/src/contract` 定义。`triggers::Trigger`、`harness::Patch`、`browser::Route`、JS 配置都不得再作为语义来源，只能是适配或被删除。 |
| I2 | 调度唯一 | 任何轮次（模型或程序）只能由内核调度器产生。适配器、传输层、程序都不得自行决定发射。 |
| I3 | 轮次统一 | 模型轮与程序轮共用同一个生命周期：组装输入 → 执行 → 效果 → 回执 → 提交 → 结束（续订 / 静默 / Grace）。只有“执行”一段按目标类型分叉。 |
| I4 | 设备无关 | 设备能力通过 `adapter::Device` 表达。设备动作的权限、资源、时效、最终验证由内核判定，适配器只执行并回执。 |
| I5 | 时间注入 | 单调微秒由宿主传入。内核线程不 sleep、不做阻塞 I/O、不等待模型或设备。 |
| I6 | 提交点复查 | 队列不缓存授权结果。每个效果在真正提交前同步复查权限、撤权、时效与最终验证。 |
| I7 | 不可回滚 | 已发生的物理动作不可回滚。状态不确定的动作不自动重放。 |

## 2. 模块与所有权

| 模块 | 职责 | 任务 |
|---|---|---|
| `kernel/src/contract/` | Trigger 契约：字段树、配置、运行状态、校验、版本与快照、权限、tg 语法、变更事件、字段表文档生成 | T01、T02 |
| `kernel/src/triggers.rs`、`harness.rs`、`lib.rs` | 在契约之上重写触发、调度入口、tg 执行；保留 Turn、Rights、效果、程序、信号、准入等原语 | T03 |
| `kernel/src/host/` | 宿主：调度驱动、轮次执行器（程序 / 模型）、协议解析、意图到效果的调度、可观测性、宿主配置 | T04、T05、T07 |
| `kernel/src/transport/` | 模型传输：请求构造、SSE 解析、取消、连接复用 | T-M1 |
| `kernel/src/adapter/` | 设备适配 trait、NDJSON 协议编解码、stdio 适配器 | T-A1 |
| `kernel/src/media/` | 八种“视频转图像”编码、时间轴缓冲区与取样 | T-V1、T-V2 |
| `kernel/src/testing.rs` | 测试设施：模拟时钟、脚本化模型、记录型设备、合成帧源 | 各任务按需扩充，冲突由集成任务裁决 |
| `kernel/src/bin/hr-host.rs` | 宿主进程入口 | T07 |
| `browser/adapter.mjs` | 浏览器设备适配器（Playwright） | T-A1 |
| `browser/panel.html` | 观测面板（内联脚本 `hrt-core` 与 `browser/panel.test.mjs` 同源测试） | T07 |

既有原语模块（`tools`、`programs`、`entries`、`signals`、`frames`、`roi`、`admission`、`prompt`、`history`、`timing`、`input`、`inference`、`executor`、`managed`、`native`、`isolation`、`vision`、`tracking`、`targets`）保留并复用。`kernel/src/browser/` 下的 `media.rs`、`visual.rs`、`worker.rs`、`tests.rs` 随旧宿主一起迁移或删除。

## 3. Trigger 契约形状

`contract::TriggerConfig` 是一棵有固定字段名的树。字段路径用点号和下标表示，例如 `source.period_ms`、`input.blocks[0].text`、`capture.feeds[1].formats`。tg 的 JSON 增量用同一棵树的名字（嵌套对象），叶子解析成规范路径。**本节是早期形状摘要，已补入 `frame_change` 以便阅读；完整字段、类型、默认值和校验规则以自动生成的 [CONTRACT.md](CONTRACT.md) 及 `kernel/src/contract` 为准。**

```
identity    id（运行时分配，T1、T1.2） ring owner scope(shared|private) group labels
source      kind(once|periodic|condition|signal|external|frame_change)
            at_ms first_ms period_ms jitter_ms
            frame_change{feed settle_ms max_wait_ms cooldown_ms noise_filter(off|standard|strict)}
            condition{ref edge(rising|falling|both) cooldown_ms}
            signal{name} external{channel}
schedule    priority missed(skip|coalesce|catch_up) max_inflight max_catch_up
limits      max_fires expires_at_us budget{rpm_class burst burst_ttl_ms}
target      kind(llm|program|macro)
            program{id version function} policy(inherit|latest|ordered|parallel|exclusive)
            exclusive_instance macro{id version}
inference   model provider effort(none|low|medium|high|xhigh|max)
            protocol(functions|compact|symbols) max_output target_ttfa_ms tool_search(off|on)
context     anchor(base|self|Tn|C<id>|node:<id>) follow rewind_after rewind_gate{tokens|bytes|turns}
            edit[](Keep|Delete|Edit)
input       blocks[]{kind(text|image|video|audio|timing|tools|program|receipts|sql) source params
                      preroll_ms sample_at(event|latest|history|reference) max_age_ms enabled}
            tools{core tail[]}
capture     feeds[]{id roi{x,y,w,h}|null scale(css|device)
                     window{latest{count max_age_ms} | at_ms | range_ms[a,b] fps | preroll_ms fps}
                     formats[] quality detail(low|high) max_frames max_bytes}
            budget{max_images max_bytes max_tokens}
view        enabled modes[] max_fps max_window_ms max_ttl_ms max_ttl_turns max_pure_rounds
output      actions[] macros[] lifecycle[] free_text max_actions
validity    max_age_ms skip_after_newer_success guards[]{kind(builtin|program) entry params}
lifecycle   enabled renew_mode(explicit|auto|once) grace
```

`contract::TriggerState`（只读运行态）：`status`（running / paused / pending_grace / in_grace / draining / exhausted / expired / revoked）、`fires`、`remaining_fires`、`last_fire_us`、`next_due_us`、`inflight`、`created_at_us`、`updated_at_us`、`version`、`generation`、`last_error`。

变更类别的补充约定：

- `pause group:watch` 和 `resume group:watch` 使用命令执行时的分组快照。只选择有 `read:identity.group` 权限、组名完全匹配且尚未终止的成员，独立检查每个成员的管理范围和暂停或恢复权限。集合为空或有任何可见成员未通过检查，整条命令拒绝。回执报告匹配数和实际变更数，重复执行不增加版本。更新组名不影响已经处理的命令。分组不支持批量删除、停止或授权。
- `list` 根据字段读权限分别显示组名与标签。面板默认只按编号筛选，开启原始数据后可用组名和标签筛选。它们是自由文本，可能进入原始事件与日志，请勿写入敏感信息。
- `identity.scope=private` 的管理操作要求调用者是创建者的原始代际或 Ring 0，并通过既有授权、方向和额度检查。限制涵盖修改、扩额、暂停、恢复、停止、删除、换代、授权和撤权。宿主仍可紧停，实例仍能按原权限续订或停止自己。查询与复制分别检查原有权限，私有管理不等于内容保密。共享档沿用显式授权，组名不赋权。
- `identity.ring`、`identity.owner`、`identity.scope` 属于 `new_generation`：只能在创建、复制或受权的 `reincarnate` 时给出，`set` 不接受。`reincarnate Tn {json}` 由持有 `reincarnate` 权的调用者发起，产生新代际（新编号），旧代际退役；任何调用者都不能升高自己的 Ring。
- `inference.protocol` 属于 `immutable`：输出协议与实例绑定的不可变前缀、配方、菜单和解析器同源，`set` 增量不能原位切换（整条拒绝，原配置、版本、配方与事件不变，在途轮次继续用旧配方）。要换协议需以 `copy`/`new` 等相容替换创建绑定到协议匹配前缀的新实例（全新协议前缀由宿主注册提供）；锚点或继承前缀协议不匹配的创建、复制与换代由前缀绑定检查拒绝。
- `source.kind`、`target.kind` 属于 `drain`：在途轮次保留配置快照，排空后生效。
- `validity.guards[i].entry` 指明最终验证绑定的动作入口（内核按入口绑定 guard）；`limits.budget.burst_ttl_ms` 是临时提额的期限。
- 增量里，可选字段写 `null` 表示清空；数组用 `{"$remove": [下标...]}` 删除元素（下标按删除前的数组计）。非可选字段的 `null` 仍然拒绝。删除与清空后整棵树重新校验，任一条规则不满足即整条拒绝。

每个字段在注册表里有一条规则：

| 列 | 取值 |
|---|---|
| 变更类别 | `immutable`（创建后不可改）、`new_generation`（改动即新代际，旧引用失效）、`drain`（在途轮次排空后生效）、`hot`（对后续轮次立即生效）、`runtime`（不可编辑，只能观察） |
| 预算影响 | 改动是否需要重新准入（周期、次数、来源类型、目标类型、额度） |
| 快照规则 | 每轮发射时捕获 `Arc<TriggerConfig>` 快照；任何编辑不影响在途轮次 |
| 权限动词 | 读 `read`、写 `write`，作用于路径前缀；前缀覆盖子路径 |

权限对象是 `(持有者, 目标 Trigger, 动词[:路径前缀])`，级别三级：`use`（行使）、`manage`（授予和收回自己发出的 use）、`manage_manage`（授予和收回 manage，只能由宿主授予）。生命周期动词：`fire`、`renew`、`pause`、`resume`、`stop`、`delete`、`copy`、`new`。运行能力动词沿用内核权限位：`hid`、`tts`、`hud`、`virtual`、`commit`、`revoke`、`signal`、`run`、`view`、`delegate_frame`。模型不能给自己授权，不能撤销宿主根授权；撤销上游授权使依赖它的下游授权级联失效。

常用别名（简明易懂）：`text` = `write:input.blocks[*].text`，`ms` = `write:source.period_ms`，`effort` = `write:inference.effort`，`capture` = `write:capture`，`tools` = `write:input.tools`，`tg` = `write:target`，`ctx` = `write:context`，`fresh` = `write:validity`。

`view` 是模型主动观察控制面（G-17/G-20，详见 `docs/ACTIVE-VISION.md`）：显式启用后，持有 `VIEW` 运行能力的 Functions 模型轮可调用核心工具 `view`，为本 Trigger 的下一次实际模型轮预约一份临时观察（预设 `wide`/`roi`/`flow`/`burst_rgb`/`burst_grid`、ROI、FPS、时间窗/预卷与有界 TTL/轮数）。观察由既有预卷/时间轴/编码管线生产，只在本轮组装时替换 capture feeds；图与注解是临时尾缀，提交时剥离，旧前缀字节不变。

## 4. tg 语言（模型侧操作语言）

```
+                              续订来源 Trigger，不增加次数和寿命
Tn+                            同上，显式写自己的编号
list                           列出可见 Trigger 及自己的权限
get Tn [path]                  查看配置与状态；无 read 权限的字段显示为不可见
new <anchor> {json}            anchor ∈ base | self | Tn | C<id>；可指定 target
copy Tn [{json}]               复制配置并附增量；不复制授权、在途状态、已消耗次数
set Tn {json}                  只输出增量；可带 "v": N 作乐观并发条件；任一字段失败整条拒绝
pause Tn | resume Tn
delete Tn                      撤销该代实例的全部运行权限并终止
stop Tn [fire|all]             fire（默认）只撤 FIRE；all 彻底销毁
renew Tn | extend Tn {json}    renew 不增加次数和寿命；extend 需要 limits 写权
grant <who> <Tn> <verb[:path]> [@|@@]
revoke <who> <Tn> <verb[:path]> [@|@@]
perms [Tn]                     自己的权限及其来源
```

Ring 暴露：Ring 2 只接受 `+`（宏由 `run` 调用）；Ring 1 默认 `+`、`list`、`get`、`set`、`pause`、`resume`、`renew`、`stop`，宿主可按 Trigger 打开完整语法（`hr-host` 的 `triggers[].management: true`，缺省关闭，且不授予权限）；Ring 0 完整。执行层检查 Ring 策略，历史里见过完整语法也不能执行。tg 只接受完整的原生工具调用或协议规定的续订字符，普通文本、推理、Feed、工具结果都不是指令。

## 5. 调度语义

- 调度器对每个 Trigger 计算 `next_due_us`，对全部活跃 Trigger 取最小值作为宿主睡眠期限；外部事件、信号、条件变化、容量变化唤醒宿主。
- 周期错过时隙：`skip` 跳过中间时隙（默认）；`coalesce` 立即补一轮并从当前时刻重排；`catch_up` 最多补 `schedule.max_catch_up` 轮。
- `schedule.max_inflight` 限制同一 Trigger 的在途轮次（周期模型 Trigger 默认 4，其余默认 1）。全局并发与 RPM 由准入控制。
- 优先级高的先发射，同级按到期时间；语音 Trigger 有独立预留。
- 预卷：调度器在 `next_due_us − preroll_ms` 发出预卷事件，宿主提前准备输入块。
- 生命周期：正常完成且没有续订即停掉来源 Trigger 并排一轮 Grace，Grace 再静默即结束；`stop` 指向目标 Trigger；`renew_mode=auto` 的 Trigger 正常完成后自动保持运行；次数耗尽、到期、撤 FIRE 分别进入 exhausted / expired / revoked。

## 6. 轮次生命周期

模型轮：组装（CachePoint 前缀 + 有序注入块）→ 传输流 → 协议解析（Functions / Compact / Symbols）→ 意图（动作、宏、tg、信号、回复、文本、结束）→ 效果调度（依赖、资源、时效、最终验证、优先级栈）→ 设备适配器提交 → 回执 → 提交分支 → 结束。

程序轮：按函数入口调用（参数 + 资源引用）→ 程序产生效果、信号、调用、回复 → 回收 → 结束。程序效果与模型效果走同一个效果队列和同一套权限、时效、最终验证。

## 7. 设备适配协议（Rust ↔ 适配器）

传输：适配器是子进程，stdio 上的一行一个 JSON 对象（NDJSON）。请求与响应用 `id` 关联；适配器可随时发 `event`；`estop` 与 `cancel` 优先处理，不排在普通请求后面。帧数据用 base64（后续可换二进制侧信道）。

Rust → 适配器：

| 类型 | 请求 | 响应 |
|---|---|---|
| `hello` | `{protocol, clock_ns}` | `{caps, clock_ns}` |
| `scene` | `{}` | `{url, title, foreground, visible, viewport{w,h,dpr}, epoch, revision}` |
| `capture` | `{roi|null, scale, format, quality, caret}` | `{frame{w,h,format,bytes}, started_ns, finished_ns}` |
| `candidates` | `{roi|null}` | `{items[{object_id, kind, label, x, y, w, h, selected, generation}]}` |
| `act` | `{op, at|null, object_id, text, button, hold_ms, count, epoch, ttl_ms, window|null, restore}` | `{status(applied|rejected|uncertain), detail, started_ns, finished_ns}` |
| `release` | `{keys[], buttons[]}` | `{released[]}` |
| `eval` | `{expr, args}`（受限 DOM 查询） | `{value}` |
| `cancel` | `{ids[]}` | `{cancelled[]}` |
| `bye` | `{}` | `{}` |

`act.op` ∈ `click`、`dblclick`、`fill`、`press`、`key_down`、`key_up`、`hold_key`、`hold_button`、`move`、`drag`、`scroll`、`hover`、`focus`、`virtual_click`。`hold_key` 的键名与 `hold_button` 的按钮名放在 `text`；`focus` 与 `virtual_click` 用 `window` 标识目标；`move` 与 `focus` 可带 `restore`（效果结束后恢复指针或焦点）。这组动作与内核的 11 个内置动作（`kernel/src/tools.rs` 的 `Action`）对应。适配器 → Rust 的主动消息：`event{kind: scene|dialog|console|user_input|navigation, ...}`、`estop{reason}`、`log{level, msg}`。

实现细则（由 T-A1 与 T-DRAG 确定，契约据此修订）：`act` 回执可带可选 `code`（机器可读的拒绝原因）；非 act 请求的失败用 `error{code,message}`；Rust → 适配器的 `estop` 无 id、单向；`scroll` 的位移写在 `text`（`"dx,dy"`）；`drag` 的起点是 `object_id` 或可选的 `from`（视口 CSS 像素，两者都给时以 `object_id` 为准），终点是 `at`；起点等于终点、缺起点或缺终点返回 `rejected`；拖动中途场景代次变化时松开按键并返回 `uncertain`（`code: epoch_mismatch`），因为物理状态已经改变；`candidates` 返回视口绝对坐标；`ttl_ms` 按排队等待计。`estop` 锁存到进程退出：宿主要恢复操作就重启适配器进程。三态语义：`rejected` 未触碰设备，`applied` 已完成，`uncertain` 可能已产生效果，宿主不得重放。

时钟：两端都用 Windows 单调时钟（Rust `Instant`、Node `process.hrtime.bigint()`），`hello` 时交换读数换算偏移；`capture` 与 `act` 的 `started_ns` / `finished_ns` 是真实取样与提交时刻。

## 8. 模型传输

```rust
pub struct ModelRequest { model, provider, input: Vec<serde_json::Value>, tools: Option<Vec<Value>>,
                           tool_choice: Option<String>, effort: Option<String>, max_output: Option<u32>, stream: bool }
pub enum TransportEvent { TextDelta(String), ItemAdded(Value), ItemDone(Value),
                          FunctionArgsDelta { call_id, delta }, FunctionArgsDone { call_id, name, arguments },
                          ReasoningDelta(String), Completed { usage: Option<Value> }, Failed { error: String }, Cancelled,
                          Other { event: String, data: Value } }
pub trait ModelTransport { fn stream(&self, req: ModelRequest, cancel: CancelToken) -> Receiver<TransportEvent>; }
```

SSE 解析必须处理 `event:` 行、多行 `data:`、未知事件（归入 `Other`，不中断）、注释与心跳、连接中断与超时。单请求取消要有确认，并以 `Cancelled` 事件结束（取消不是传输失败，宿主据此记账）。连接复用与预热在传输层实现。测试用合成 SSE 夹具（`kernel/tests/fixtures/sse/`）和归档记录（`kernel/benchmarks/*.jsonl`），不发起真实网络请求。

端点 URL 由供应端配置给出：官方 DeepSeek 是 `https://api.deepseek.com/responses`，OpenDesign 网关是 `https://amr-link.open-design.ai/v1/responses`。宿主只在 `FunctionArgsDone` 上执行工具调用；`ItemDone` 带原始项，仅供审计，同时监听两者会重复执行。

## 9. 可观测性事件

`ObsEvent { seq, at_us, kind, trigger: Option<Handle>, round: Option<u64>, data: Value }`。`kind` 至少覆盖：`trigger.created`、`trigger.config_changed`（含前后差异与操作者）、`trigger.state_changed`、`trigger.fired`、`trigger.pre_roll`、`trigger.finished`、`round.started`、`round.assembled`、`round.first_token`、`round.first_action`、`round.committed`、`round.finished`、`round.aborted`、`effect.queued`、`effect.dispatched`、`effect.applied`、`effect.rejected`、`effect.uncertain`、`grant.changed`、`admission.wait`、`admission.denied`、`frame.captured`、`frame.dropped`、`frame.selected`、`frame.missing`、`program.enqueued`、`program.started`、`program.finished`、`program.cancelled`、`estop`。

## 10. 编码与时间轴约定

编码名（`capture.feeds[i].formats` 的取值）：`raw`、`flow`、`rgb`、`rank`、`slit`、`boxes`、`glyph`、`trail`、`grid`。

```rust
pub struct EncodeRequest<'a> { frames: &'a [FrameView], format: Encoding, params: EncodeParams, events: &'a [InteractionEvent] }
pub struct EncodedImage { width, height, pixels: Vec<u8> /* RGBA8 */, annotations: Vec<Annotation> }
pub struct Annotation { kind, bbox: Option<Roi>, label: String, clickable: bool }
```

每个编码的算法、参数、标注规则写在 `docs/ENCODINGS.md`，实现与文档逐条对应。时间轴（`media::timeline`）保存带时间戳、几何、场景标识的帧，按 `FeedSpec` 取样，返回 `Selection { frames, actual_times, missing, truncated }`；采集不到的历史报告缺失，不补造。

## 11. 验证

见[测试分层与复现](TESTING.md)。脚本化模型和合成设备用于验证执行语义，真实浏览器还需要验证采集、页面变化和动作回执。
