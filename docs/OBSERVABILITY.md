# 可观测性（obs）

本文是 T-O1 的实现说明：事件模式、事件总线、汇聚投影、JSONL 落盘、本机面板服务与面板前端。
参见 [架构约定](ARCHITECTURE.md) 第 9 节及 `kernel/src/obs`。

代码位置：

| 文件 | 内容 |
|---|---|
| `kernel/src/obs/event.rs` | 事件模式 `ObsEvent`、`EventKind`、句柄线格式 `TriggerRef` |
| `kernel/src/obs/bus.rs` | 有界环形事件总线与订阅游标 |
| `kernel/src/obs/projection.rs` | 汇聚投影与汇总指标 |
| `kernel/src/obs/sink.rs` | JSONL 落盘（后台线程、按大小轮转）与总线泵 |
| `kernel/src/obs/panel.rs` | 只绑定回环的最小 HTTP/1.1 面板服务 |
| `browser/panel.html` | 面板页面与内联脚本 `hrt-core`（纯函数投影、指标、渲染；由 `browser/panel.test.mjs` 测试） |

## 1. 事件模式

```rust
pub struct ObsEvent {
    pub seq: u64,                 // 由总线分配，从 1 起单调递增
    pub at_us: u64,               // 宿主注入的单调微秒（ARCHITECTURE I5）
    pub kind: EventKind,          // 见第 2 节
    pub trigger: Option<Handle>,  // 目标 Trigger
    pub round: Option<u64>,       // 轮次编号
    pub data: serde_json::Value,  // 每种 kind 的字段，见第 2 节
}
```

线格式是一行一个 JSON 对象，字段名固定为 `seq`、`at_us`、`kind`、`trigger`、`round`、`data`：

```json
{"seq":26,"at_us":1660000,"kind":"effect.applied","trigger":{"kernel":1,"slot":0,"generation":1},"round":1,"data":{"effect_id":1,"op":"click"}}
```

- `trigger` 的线格式是 `{"kernel","slot","generation"}`。标签由投影计算：首代为 `T{slot+1}`，之后为 `T{slot+1}.{generation}`（例如 `T1`、`T1.2`）。
- `kind` 在线上是字符串。30 个已知名字之外的字符串解析为 `EventKind::Other(String)`，再序列化时原样写回，新生产者的事件不会被旧消费者丢掉。
- `data` 缺省为 `null`；生产者应当写对象，并且**不得放密钥**（见第 7 节）。

## 2. 事件表

`kind` 覆盖 `ARCHITECTURE.md` 第 9 节列出的全部 30 种。下表给出每种事件在 `data` 里应当带的字段，以及投影如何使用它。
表中未列出的字段会被忽略；除特别说明外，字段缺失时投影保持原值。

| kind | `data` 字段 | 投影用途 |
|---|---|---|
| `trigger.created` | `config_version`（或 `version`）、`source`、`status`、`next_due_us` | 建立 Trigger 视图；状态缺省 `running` |
| `trigger.config_changed` | `version`（或 `config_version`）、`actor`（或 `from`，操作者）、`changes[]{path,before,after}` | 更新配置版本；记录变更前后与操作者 |
| `trigger.state_changed` | `from`、`to`、`error`、`next_due_us` | 更新状态、最近错误、下次到期。`to=revoked` 且 `scope=capabilities` 时仅记录撤权，`note` 列出收回的能力，`actor` 标明操作者。保留当前运行状态，不发 `trigger.finished` |
| `trigger.fired` | `next_due_us` | 发射计数 +1；更新下次到期 |
| `trigger.pre_roll` | `lead_ms`（仅记录） | 预卷计数 +1 |
| `trigger.finished` | `status`、`reason` | 状态缺省 `finished`；记录结束原因；清空下次到期 |
| `round.started` | `target`（`llm`/`program`/`macro`）、可选 `origin`（`direct`/`macro_step`）、`root_round`、`parent_round`、`via`（`program`/`signal`）、`invocation`、`step` | 建立轮次时间线；轮数 +1；计入在途；宏步骤产生的子轮携带父轮/根轮/调用/步骤关联（见 2.1） |
| `round.assembled` | `blocks` 等（仅记录） | 组装完成时刻 |
| `round.first_token` | — | 首 token 时刻与时延样本 |
| `round.first_action` | — | 首动作时刻与时延样本 |
| `round.committed` | `branch`、`effects`、`effect_ledger{queued,dispatched,applied,rejected,uncertain}` | 提交时刻与分支标识；`effects` 保持既有语义=本轮 `dispatched` 数，`effect_ledger` 为本轮自身实际计数快照（additive，见下） |
| `round.finished` | `outcome`、归属字段同上；模型轮/宏调用者轮经 `finish_round` 或 program 轮终态路径带 `effect_ledger{queued,dispatched,applied,rejected,uncertain}` | 结束时刻与结果；移出在途；**轮次结束**（不等同于提交或设备回执）；`effect_ledger` 为本轮自身实际计数快照（additive，见下，含 Kernel 内置工具） |
| `round.aborted` | `reason`、归属字段同上；模型轮/宏调用者轮经宿主 `fail_round` / `abort_round_without_turn`、program runner 终态路径带 `effect_ledger{queued,dispatched,applied,rejected,uncertain}` | 中止时刻与取消原因；移出在途；记入取消列表；`effect_ledger` 是轮移除前已结算的实际计数快照（additive，见下，含 Kernel 内置工具） |
| `effect.queued` | `effect_id`、`op`；模型 Functions 的显式效果另带 `seq`、`resources`，有额外类时带 `extra_resources`（仅记录，不参与投影）；宏步骤另带归属字段 | 建立效果记录；直属轮效果数 +1，派生效果只计入直接父轮的 `derived_effects` |
| `effect.dispatched` | `effect_id`、`op`、`ticket`（派发后）；宏步骤另带归属字段 | 派发时刻与设备票据 |
| `effect.applied` | `effect_id`、`op`，设备回执带 `ticket`，宏步骤另带归属字段 | 效果已应用。宿主本地输出不计设备确认，设备时延须匹配派发记录。点击与填入的成功计数见第 5 节 |
| `effect.rejected` | `effect_id`、`op`、`reason`；宏步骤另带归属字段 | 拒绝状态与原因；**设备结束**（未到设备时为拒绝终态） |
| `effect.uncertain` | `effect_id`、`op`、`reason`；宏步骤另带归属字段 | 不确定状态与原因（不自动重放，ARCHITECTURE I7）；**设备结束** |
| `grant.changed` | `holder`、`verb`、`path`、`level`、`action`、`source`、`cascaded` | 授权变更与来源 |
| `admission.wait` | `reason`、`wait`（true）、`waited_us`（或 `wait_us`、`waited_ms`） | 预算等待次数、累计与最长等待 |
| `admission.denied` | `reason`、`wait`（false） | 拒绝次数与最近原因 |
| `trigger.event` | `outcome`（`merged`/`dropped`）、`source`、`name`、`reason`、`opportunity_us`、`at_us`、`waited_us`、`attempts`、`merged`、`merged_into` | additive 广播事件 pending 回执；当前未参与原有 Trigger 计数，不伪造轮次或送达 |
| `frame.captured` | `feed` | 该 feed 采集数 +1，更新首末时刻 |
| `frame.dropped` | `feed`、`count`（缺省 1）、`reason` | 丢帧数与最近一次丢帧原因 |
| `frame.selected` | `feed`、`count`（缺省 1） | 选中帧数 |
| `frame.missing` | `feed`、`count`（缺省 1） | 缺帧数 |
| `program.enqueued` | `program`、`function`、`instance`（可选） | 进入程序队列（每次入队一条） |
| `program.started` | 同上 | 队首的同标识条目转为运行 |
| `program.finished` | 同上、`status` | 移入最近结束 |
| `program.cancelled` | 同上、`reason` | 移入最近结束；记入取消列表 |
| `estop` | `reason`、`source` | 紧急停止计数与最近一次 |

未知 `kind` 只计入 `counts.events`，不做任何解释。

**轮次效果账本快照（additive）：** `round.committed`、模型轮/宏调用者轮经 `finish_round` / program runner 终态路径发出的 `round.finished`，以及模型轮/宏调用者轮经宿主 `fail_round` / `abort_round_without_turn` 或 program runner 终态路径发出的 `round.aborted` 附带 `effect_ledger` 对象；五个计数均为**该轮自身**的 `EffectLedger` 快照：`queued`（本轮曾排队的直属效果总数）、`dispatched`（实际交给设备桥/宿主输出的效果数）、`applied`（设备/宿主报告 applied）、`rejected`、`uncertain`。快照在轮账本完成本次派发/终态更新之后、轮从表移除/提交事件发射之前取得，所以迟到 `round.aborted` 可携带 `applied>0`：**aborted 不等于没有副作用，也不代表 applied 已撤销**。既有 `effects` 键语义保持不变：`round.committed.effects` 仍只等于本轮 `dispatched`（不是本轮 applied，也不是同期其它轮的效果总数），`round.aborted` / `round.finished` 的既有 payload 只新增 `effect_ledger`，不新增 `effects` 键；审计者应将各轮 `effect_ledger.applied/rejected/uncertain` 按轮相加来核对实际设备效果，而不能只合计 `round.committed.effects`。账本只计直属轮效果，**不含宏派生效果**：宏步骤的点击等效果以宏归属事件（`round=null`/`invocation`）记录，调用者轮的 ledger 只反映它自己的直属效果（可能为零），两者不可混算；`queued` 对 program 轮由 program 入队账本计、对模型轮取已接受直属 `effect_ids` 数。`effect_id` 是轮内局部编号。同一轮的统计可按 `round` 和 `effect_id` 核对。跨重启核对单个设备动作时，请使用持久模式的 `action_id`。`round.started`/`round.assembled` 等非终态事件不带此字段。**program 流归因：** 程序轮经 `ctx.act` 等产生的每个本地内核效果 stream 在入队时绑定到该轮（`RoundState.effect_streams`），设备桥只把 dispatched/终态账本与事件 `round` 归因到该轮，不改变设备 planned/held/release 策略；支持一个 program 轮多个顺序本地 effect streams。`queued` 由 program 入队账本计，`dispatched` 在到达设备桥时计一次，applied/rejected/uncertain 按实际本地终态事件计一次：EffectApplied→applied、EffectRejected→rejected、EffectUncertain→uncertain（包括 dispatch 前的拒绝），不把 kernel 通用 Failed 状态一概归 uncertain。程序 call id 绑定到流并作为该流 `effect_id`，queued/dispatched/applied/rejected 事件共用同一 id，投影按 `(round,effect_id)` 合并，多个本地效果不会出现 phantom queued 或 id 错位；host-output Display 只有 queued/applied 事件（没有设备 EffectDispatched），device-backed 效果才有 dispatched 事件，账本 `dispatched` 仍计到达桥的本地效果数。**Kernel 内置工具。** 内核接收一个类型化调用后，按该轮的单一流记录一次排队，效果编号为 1。进入设备桥时计一次 dispatched。派发前的守卫否决计入 rejected，dispatched 仍为 0。桥内拒绝、收到设备回执、宿主直接输出各由对应路径结算一次。设备结果未知时保留 uncertain。未成功创建流的参数错误不会增加排队计数。宏派生步骤按自己的归属事件查询，不计入调用者的直接效果。

**`hr-host` 最终摘要的 retained 轮次计数。** `hr-host` 退出前最后一行 JSON 摘要的 `rounds` 计数同一份 retained 总线快照中的 `round.started`；additive 的 `rounds_committed` / `rounds_aborted` 在同一快照中分别计数 `round.committed` / `round.aborted`。它们不是 `Projection.summary()` 的投影计数，也不是 durable 历史总数：总线环有界，环满时最旧事件被淘汰并计入 `events.dropped`。`events.dropped == 0` 时保留事件覆盖本进程全部事件历史，三个计数与 JSONL 对应种类计数一致；`events.dropped > 0` 时保留计数可能低估实际发生轮次（`0` 仍可以是合法观测，例如确实没有该类事件），需要完整跨运行审计时应按 `host.started.run_id` 分组读取 JSONL 或轮转备份。新增字段不改变退出码、既有摘要键或状态机。

**接受载荷预算拒绝的 typed 回执（additive，G-Integration-4）。** 仅当 per-Host accepted-payload 账本 `HostAcceptedPayloadBudget` 拒绝下一个模型事件时，`round.aborted.data`（普通模型轮，以及因宏模型步骤预算拒绝而失败的直接宏调用者轮）与 `macro.finished.data`（宏模型步骤预算拒绝）额外带 `payload_budget:{"scope":"normal_pool"|"macro_pool"|"host_total","limit_bytes":N}`：scope 标出命中的 normal/macro 子池或 Host 总门，limit_bytes 是该门当时的上限（默认 normal/macro 各12582912、总界25165824；仅测试可注入更小上限）。旧 `reason`、`macro.finished.steps[].detail` 文本与所有既有字段不变；事件长度固定、不回显被拒或已接受 payload，无自动重试；取消/超时/estop/普通失败等非预算拒绝不带此字段。只读查询见 `Host::{accepted_payload_reserved,normal_model_payload_reserved,macro_model_payload_reserved,payload_budget_snapshot}`（total==normal+macro）；没有按字节事件。

**进程中断时的设备归属。** 启用持久检查点后，应结合恢复版本、Trigger 句柄、轮次和根轮次解读 `RecoveryReport.uncertain`。轮次编号只在本次 Host 生命周期内有效。

- `device_request` 是派发前的保守记录。每次调度设备工作前，Host 查找仍有等待调用的内核流，按可归属的轮次各写一条。它覆盖设备已接收、Host 尚未拿到票据时退出的窗口。资源等待、依赖和最终权限检查都可能使动作没有发出，因此条数不能当成执行次数。写入失败会阻止本次发送并触发急停。
- `device_effect` 是后续检查点中仍待回执的设备票据。先前已收到票据的动作与同轮新一批待派发的动作可以同时存在。旧动作的回执结清后，新动作仍需独立经过派发前检查。已经结束的历史调用不会凭累计计数再次生成待派发记录。
- 归属优先使用设备 owner。对没有 owner 的本地流，Program 从绑定且仍可查到的 Program 轮取归属，宏步骤从记录的调用轮取归属。这些字段只用于审计，不改变设备授权、按键保持、取消或释放行为。缺少归属依据时保留未知值。模型请求中断、Program 或宏调用被放弃，与设备结果未知可以同时报告。
- 这两类记录都不能证明物理动作成功或失败。重启不会恢复旧票据、补发回执或重放动作。显式恢复 Trigger 后，外部事件源仍需收到新事件才会执行。

在仓库根目录运行 `cargo test --locked --manifest-path kernel/Cargo.toml --test recovery_process device_dispatch::`。测试使用模拟设备和独立子进程，覆盖派发时退出、正常写盘后等待回执时退出、同轮再次派发、并发轮次恢复出的下一请求前缀，以及写盘失败阻止发送。

**按动作读取回执。** 持久模式下，Host 端可用 `host.device_receipts().find(|r| r.id == id)` 读取最近的设备结果。派发和终态事件共享 `action_id`，由启动时的下一检查点版本、内核流和调用号组成，仅在同一检查点谱系内唯一。记录关联 Trigger、轮次、效果编号、宏调用号（如有）、数字票据和 Host 时间，不保存操作参数、设备错误原文或画面。仅统计经过设备桥的动作，不含管理消息和宿主直接输出。
**纯只读预检的持久收据投影。** `hr-host --config <durable配置> --recovery-check --recovery-receipts`（仅纯检查，不能与 `--recovery-resume` 同用）输出 additive 的 `persisted_device_receipts: {total, returned, omitted, records}`。它直接来自解码的 `checkpoint.pending.device_records`，保留 raw `pending`/`applied`/`rejected`/`uncertain` 与原有字段，不调用恢复后的 `Host::device_receipts()`、不把 `pending` 改写成 `uncertain`、不截断到运行时256历史。`records` 为持久化存储顺序的最后至多 **512** 条原始 `DeviceRecord`（固定显示尾部，不按时间排序；不是持久化/有效性上限）；`total` 是全部 raw 条数，`returned` 是实际数组长度，`omitted=total-returned`。因此合法 256 条已结算历史 + 未完成 pending/possible（total≥257）全部返回；超过512时明示省略元数据而不静默丢弃；空或缺失列表/无 checkpoint 为全零加 `records:[]`。
- 该字段是 persisted raw evidence 的形状投影，**仅 checkpoint 解码/serde 形状校验**，并非运行时已验证收据或权威结果：纯预检未调用 `recover_receipts`，不检查其会话/单调性/唯一 ID/票据-结果语义，也不授权、不重放、不改变设备权限。只含 `DeviceRecord` 已脱敏的 typed 数字/枚举/句柄字段，无参数、错误原文、帧、路径、载荷或可执行句柄。没有新 flag 的旧 `--recovery-check` 输出字节完全不变；新 flag 只允许 pure recovery-check，误用为 typed exit2/stdout 空且读取配置前拒绝；仍不 boot Host、不取锁、不写文件，corrupt fail-closed且快照字节/mtime 不变。详见 [RECOVERY.md](RECOVERY.md)。

- `possible` 是派发前候选，可能仍在等资源或被守卫拦截。`pending` 表示设备已返回票据，重启后归为 `uncertain`。`applied`、`rejected`、`uncertain` 记录已结算的结果。重启后保留的候选和未知结果只供查看，不会生成可执行请求或反复触发恢复告警。
- 复用现有原子检查点，已结算结果在下一次成功保存时持久化。若在两次保存之间退出，以最后成功保存的证据为准。保留最近 256 条历史记录和当前未完成的票据。恢复时未决项转入历史，同样受此上限约束。未开启持久化时迭代器为空。离线回归见 `kernel/tests/host_recovery.rs`：恢复后的 256 条历史在实时结算时按 FIFO 淘汰，pending 票据单列而不提前挤出历史；`256 条历史 + 1 条 pending` 的原始检查点恢复为 256 条并以 `uncertain` 结尾。
- 旧版 v1 检查点可读取。空历史不写新字段。旧程序会拒绝含新字段的文件，降级前须保留升级前的检查点与配套归档，核对外部效果后再恢复。写入超出读取上限将失败并保留上次有效版本。恢复时回执身份（非零且属于此前谱系的会话、唯一 `action_id`、`ticket` 与结果类型匹配）无效、重复或超出当前会话的检查点拒绝启动且不改写文件（离线回归 `kernel/tests/host_recovery.rs::invalid_or_duplicate_device_receipt_identity_checkpoint_fails_closed`）。缺少 `device_records`（空历史）的旧版 v1 检查点可读取并恢复为空历史，随后新动作以新会话记录且不复活被省略的旧记录（离线回归 `kernel/tests/host_recovery.rs::legacy_v1_checkpoint_without_device_records_restores_and_records_new_receipts`）。

**恢复描述符的 owner 与 attributed 归因：** `RecoveryReport` 的 `abandoned`/`uncertain` `PendingItem`（以及 checkpoint `pending` 描述符）里，`device_effect` 的类型/id 与既有 owner `round` 语义不变：Model/Macro 等已有 owner 的设备效果仍按原 owner 字段与原有 liveness/covered 抑制规则列出；覆盖判定仍只看 owner 轮，attributed 绝不会让描述符被隐藏。Program 本地流的 pending owner 仍是 `None`（不改变设备策略、held/release 或自动重放）。若该 owner 为 None 的待排空效果带有绑定归因轮，且对应仍有存活 `RoundKind::Program` 轮，则恢复报告 `device_effect` 的审计字段 `round`、`trigger`、`round_root`、`epoch` 取自该 Program 轮，与崩溃前 `effect.dispatched` 的 `round`/账本对应；归因缺失、过期、指向非 Program 或轮已不在表时保持字段为 null。attributed 只用于审计报告元数据：不会重建存活轮、不恢复 pending device、不补发 receipt、不自动重放旧效果；`program_request` 仍可另列为 `abandoned` 轮。跨重启 round 是 Host-local 编号，需结合恢复 revision/Trigger handle 核对；单动作历史按 `action_id` 查询。旧的未知效果不可取消或重放。

**直属效果与派生效果分账。** 一轮 Model/Program 自己排队的效果事件带 `round`，键是 `(round, effect_id)`，面板按 `round` 显示所属分支。宏步骤提交的效果跑在宏自己的本地内核 stream 上，没有自己的宿主轮次：`round` 保持 `null`，绝不能伪造成父轮，否则轮次的首动作/提交/结束会被污染。它们改用归属字段 `origin:"macro_step"`、`root_round`（根轮）、`parent_round`（直接父轮）、`invocation`、`step`、`effect_id`（调用内从 1 起单调递增的局部序号：同一次调用内每个新接受的效果都取下一个整数，前一效果终结后绝不复用、不回退；只有不同调用/重试/并发宏之间才可重复从 1 起，并由 `invocation`/`stream` 隔离）、`step_ticket`（宏运行器步骤票据）、`stream:[kernel,sequence]`（唯一内核流）与设备 `ticket`（dispatch/applied/rejected/uncertain 时）。同一调用内的同一效果在队列/派发/终态之间按 `(invocation, effect_id, step)` 合并，键字符串为 `macro:<invocation>:<effect_id>:<step>`；并发宏的相同局部 `effect_id` 因 `invocation` 与 `stream` 不同绝不合并。
只有**既没有 `round`、也没有 `invocation` 归属**的效果事件才是未归属事件：不与任何条目合并，各自成为一条 `anon:N` 并计入 `counts.effects_without_round`。带宏归属的 `round=null` 事件不计入这个异常计数。`summary.effects`/`Projection` 中每个宏效果一条记录，`origin`、`derived`、`root_round`、`parent_round`、`invocation`、`step`、`step_ticket`、`stream`、`ticket` 与状态一起输出；`RoundView.effects` 是该轮直属与派生之和，另用 `direct_effects` 与 `derived_effects` 分开计数，派生效果只加在其直接父轮上，任何聚合只数一次。`counts.effects_*` 与 `counts.actions` 仍按事件各计一次，不因同时归属父轮而重复。
**宏事件（`EventKind::Other`，见 `docs/MACROS.md` 第 11 节）**：`macro.invoked`、`macro.step`、`macro.model.request`、`macro.finished` 在 `data` 带 `origin:"macro"`、`root_round`、`parent_round`、`invocation`；`macro.step` 的 `entries[]` 对每个 started/finished 步骤给出 `id`、`phase`、`status`、`step_ticket`、`stream`（效果步骤）、`child_round`/`child_rounds`（程序/信号子轮），`macro.finished.steps[]` 保留同样关联与终态。`macro.model.request` 另带 `step_ticket` 与 `deadline_us`（调用开始 + `max_wall_ms` 的绝对期限），只表示真正发出了宏模型请求（先通过共享准入额度），不新增宿主轮次；待准入期间不发此事件。模型步骤收到 provider 的 `Completed{usage}` 时，其 `macro.step` finished 条目与 `macro.finished.steps[]` 条目带 `usage` 原始对象（没有回执则缺省），不混入父轮的 `round.committed` 用量或 `Host::model_counters()` 的轮次数。
**父子轮关联**：宏步骤的 `program` 子轮与 `signal` 子轮在 `round.started`、`round.finished`/`round.aborted` 的 `data` 带 `origin:"macro_step"`、`root_round`、`parent_round`、`invocation`、`step`、`via`（`program`/`signal`）。`step_trace` 在宏步骤上记录 `child_round`（程序）或 `child_rounds`（信号）。`root_round` 是没有宏链时的顶层轮；`parent_round` 是直接调用宏的轮。普通调度轮没有 `parent_round`（为 `null`），`root_round` 为自己。
**四种结束时刻分开、缺值保持空**：`round.started` 的 `at_us` 是轮次开始；`round.committed` 是提交；`round.finished`/`round.aborted` 是**轮次结束**；已派发设备效果的 `effect.applied`/`rejected`/`uncertain` 是**设备结束**。宏调用另按 `macro.finished` 的 `started_us`、`outcome_us`（运行器决定结果）、`device_end_us`（最近一次已接受设备效果的终态收集时刻；没有设备效果时为 `null`）、`finished_us`（所有效果排空、终态可交付的时刻，等于事件 `at_us`）与 `drained:true` 分开记录。`round.first_action`/回执不会替宏效果填值：父轮没有直属点击时 `first_action_us`、commit/receipt 仍为空，宏延迟从 `macro.invoked`/步骤/效果事件独立计算。`LatencyReport` 把宏效果按同一键分成 `derived_effect_events`（逐事件计数）与 `derived_effects`（每效果一条）并挂到父轮 `derived_effects`，不混入父轮 `effects` 与阶段时延，不进入 `unassigned_effects`；`overall.device_commit` 对有派发记录的直属与派生已应用效果各取一次样本。
**JSONL 与面板对齐**：JSONL 是 `ObsEvent` 的逐行原样写作，逐字段等于面板 `Projection` 所读的事件；`docs/MACROS.md` 与 `browser/panel.test.mjs` 对同一归属字段给出正例。面板效果表新增“归属 / root→parent / 调用 / 步骤 / stream / step ticket / 设备 ticket”列，直属显示“直属”，宏派生显示“派生”并落到直接父轮的分支。
**排空范围与迟到终态口径（T8 followup）**：`macro.finished` 的 `drained` 守卫只等待本宿主仍持有的**已接受设备效果**（`MacroInvocation.effects`）全部终结，不等待尚未回复的 `program` 子调用或 `signal` 接收者。墙预算耗尽或取消先确定 `outcome_us`；此时仍在设备在途的效果保留归属，迟到回执到达后才发 `macro.finished`（`finished_us` 不早于 `outcome_us` 与 `device_end_us`；超时路径常见 `outcome_us < device_end_us == finished_us`，普通成功路径 `device_end_us` 可等于或早于 `outcome_us`），`outcome` **不因迟到成功而改写**：超时保持 `Failed(Timeout)`，撤权/急停等取消保持 `Cancelled(...)`。若取消后设备仍对已提交动作回报成功，该回执更新 `device_end_us`，并可在 `macro.finished.steps[]` 中把对应步骤记为实际 `Done`（其余未开始步骤 `Skipped(Aborted)`），但不复活调用、不重放。宏超时/结束时仍未回复的 `program` 子轮不被取消也不阻塞 `macro.finished`：它继续独立运行并保留 `origin/root_round/parent_round/invocation/step/via` 归属，宏的终态已经按 Timeout/Cancelled 交付；这是排空范围（设备效果）与子调用生命周期的明确边界。未发生设备终态、且宏没有待排空效果的正常返回/失败则 `device_end_us=null`。
**宏每次调用的权威派生效果 totals（additive `derived_effect_ledger`，Issue #10 P1）：** `macro.finished` 新增可选对象 `derived_effect_ledger:{queued,dispatched,applied,rejected,uncertain}`。它只汇总**本次 invocation 自己的直属已接受效果**：宏步骤调用获准内核流并注册的效果为 `queued`；到达设备桥提交点（含桥内拒绝及宿主输出 `speak`/`display`/`announce`，不表示物理设备已发送；内核/调度在到达桥之前拒绝的不会增加 dispatched）的计数为 `dispatched`；权威终态各归一类：设备 Applied→applied，桥/设备/内核拒绝或派发前撤销→rejected，未知回执/取消后迟到仍未知/收集失败无终态→uncertain。没有效果步骤的宏仍发布全零对象（合法）；旧日志没有该字段表示“未记录”，不是零。快照在 `macro.finished` 发射前、`forget_macro_effects` 前从 bridge 的本次 invocation 效果权威表聚合：每个已接受效果只计一次；迟到或重复终态不重复计数/不改写首次终态；不扫描事件日志、steps、Projection 或 caller round ledger。**作用域/边界：** 这些 totals 不加入调用者的 `effect_ledger`/`effects`，宏效果事件仍 `round=null` 并使用 `origin:"macro_step"`/`invocation`/局部 `effect_id` 归因；宏步骤启动的程序/信号子轮效果属各自子轮 `effect_ledger`，不计入父宏本对象；嵌套或兄弟宏调用各自拥有独立 invocation 与自己的 `macro.finished` 快照，父 invocation 只聚合匹配自己 invocation 的效果，不聚合子调用/子轮效果（不双计）。调用者轮的 `effect_ledger` 仍只反映其直属效果，可与本对象分列核对；Projection/Report 的 derived 效果仍由事件逐效果合并，无派生 durably 归档/long-term round totals：本字段仅存在于 `macro.finished` 事件/JSONL、与旧 consumer 兼容（未知字段忽略），不新增 checkpoint/archive 持久字段、不改阈值/权限/调度/既有字段，也不证明物理动作成功或作为跨重启完整历史。
**主动观察控制面（G-17/G-20）审计事件** 以 `EventKind::Other` 字符串发射，投影只记录；字段与衰减原因见 `docs/ACTIVE-VISION.md` §5。

| kind | `data` 字段 | 说明 |
|---|---|---|
| `view.armed` | `mode`、`format`、`roi`、`window`、`fps`、`ttl_ms`、`ttl_turns`、`token`、`version`、`armed_at_us`、`expires_at_us`、`remaining_turns`、`round` | 接受预约；只作用本 Trigger 的下一次实际模型轮 |
| `view.served` | 同上（`remaining_turns` 为本次扣减后的余量）+ `round` | 预约挂到一次实际模型轮；随后的 `round.assembled.view` 带同一快照，`media` 数组含 `feed=2147483646` 的 view 报告 |
| `view.decayed` | 同预约规格字段 + `reason`（`ttl expired` / `turn budget spent` / `configuration version changed` / `trigger retired or generation changed` / `trigger stopped` / `view disabled` / `view mode no longer allowed` / `view permission revoked` / `scene changed` / `clock went backwards` / `no scheduled next round for the preroll window` / `host estopped`） | 预约失效/衰减；到期或撤权后下一轮按默认配方或在内核拒绝下显式失败 |

`round.assembled` 新增可选字段 `view`（无 view 时为 `null`）；`frame.*` 对临时 view Feed 使用保留 feed 号 `2147483646`。

**程序队列的标识**：`program::function#instance`（有 `instance` 时）、否则 `program::function@<round>`（带轮次时）、否则 `program::function`。`program.enqueued` 每次都开一条新记录；`started` 落到同标识里最早的一条 `enqueued`，`finished` / `cancelled` 落到同标识里最早的一条 `running`（没有则任意最早一条）。同名并发条目因此不会合并。

## 3. 事件总线

`EventBus` 是有界环形缓冲，克隆后共享同一缓冲与计数。

- `emit` / `emit_event` 分配下一个 `seq` 并返回；缓冲满时丢弃最旧事件并累加 `dropped`。`emit` 只在环形缓冲的互斥锁内做 O(1) 的入队，不等待订阅者、不做 I/O、不触碰文件或网络。
- `snapshot(since_seq)` / `snapshot_with_stats(since_seq)` 返回 `seq > since_seq` 的全部保留事件，顺序递增；后者在同一互斥锁内同时给出与这份精确快照一致的 `stats()`。保留事件的 `seq` 从最旧到最新连续递增，因此实现用起点算术定位后只克隆 `seq > since_seq` 的新尾部（`VecDeque::range`），不遍历/不克隆更旧保留项：游标早于最旧保留项时返回全部保留事件，等于最新或更大时返回空；语义、`stats/dropped/latest` 与淘汰规则不变。
- `subscribe()` / `subscribe_since(cursor)` 返回游标式订阅：订阅者从共享环形缓冲读取，按 `seq` 严格递增交付，不占额外内存。缓冲淘汰造成跳号时，`lagged()` 给出被跳过的条数。`next`/`next_timeout`/`poll` 的下一事件同样按连续 `seq` 直接定位保留项，只有真正交付的保留事件被克隆。
- `stats()` 返回 `latest_seq`、`emitted`、`dropped`、`retained`、`capacity`。

默认容量 4096（`DEFAULT_CAPACITY`）。

### 3.1 溯源审计观察者（P06）

`EventBus::add_observer(EventObserver)` 是宿主构造期的同步、无游标观察者：每个已分配 `seq` 的事件按顺序交给回调，不等待订阅者，也不占订阅游标。正常路径没有观察者，`emit` 不克隆事件且零额外内存。

只有 `audit.query_enabled=true` 时，Host::try_new 才把事件投影到 `host::audit_index::AuditIndex`（默认容量 4096，配置 `audit.capacity`，上限 65536；满时淘汰最旧记录并计 `dropped`）。投影在事件发出时即完成且只保留白名单结构：枚举/标识、数值 id（含 `step_ticket`）、合法宏步骤 id 字符串 `step`、配置字段路径、AnyMatching 隔离原因的专用闭集 `quarantine_reason`，以及 reason/error 的固定类别；绝不保留模型输出、页面文本、工具参数、SQL、完整配置 before/after 值或密钥。`round/failures/config_changes` 的 `trace` 查询只读这个内存索引，不读原始事件总线或 JSONL。详见 `docs/PROVENANCE.md`。

**可选 durable audit journal（PHASE51，默认关闭）。** `audit.journal.path` 显式指定本地文件后，Host 安装一个同源观察者在事件总线观察者回调中把事件预脱敏为**同一份 `AuditRecord`**，再 `try_send` 到容量 1024 的有界异步队列，由专用 writer 线程以 append-only JSONL 落盘；观察者回调不执行磁盘 I/O、不等待 writer；不要求 `audit.query_enabled=true`，路径为 null/缺席时行为与旧版完全相同且不创建文件。每行固定字段 `{v:1,journal_seq,prev,record,hash}`：`record` 仅含 AuditIndex 白名单公共结构（kind/enum、id、round/trigger、数值、配置字段路径、reason/error 固定类别、合法宏步骤 id 字符串 `step` 与数值 `step_ticket`），原始模型/页面/工具/SQL/provider 内容、api_key、before/after 和未知字段绝不进入日志；`hash` 是固定结构体 canon JSON 的 SHA-256，`prev` 绑定上一行 hash（首行64个0），`journal_seq` 从1连续递增并跨 Host 重启续接。

启动/读回 `DurableAuditJournal::open`/`read_audit_journal` 对已有文件**整文件 fail-closed 校验**：缺尾换行（tail截断）、空/坏JSON行、中段损坏、`journal_seq` 断号、`prev` 断链、hash不匹配、文件超过配置 `max_bytes` 都报错拒绝 Host 启动，不自动截断、修复或改写已有字节；显式 opt-in 路径不存在时才创建空文件，不伪造历史。`DurableAuditJournal::open` 在句柄生命周期内对旁车 `<path>.lock` 持独占 OS 文件锁（该文件不含审计数据，关闭后保留），同一 journal 路径的第二个 live writer 启动时返回 already-owned 错误，防止两个 writer 各持旧 `last_hash`/`journal_seq` 交错追加破坏哈希链；只读 `read_audit_journal*` 与 CLI 检查不取得写锁，可在 Host 运行期间读回（活动写入可能正在追加，读回仍按文件当时字节做整文件校验）。`max_bytes` 为 1024–67108864 的硬上限；writer 判定下一记录将越界（当前字节数 + 该行净增字节 > `max_bytes`）时丢弃该记录并计 `dropped_capacity`，不轮转/覆盖旧行，所以文件保持有界且只追加。`fsync_each_record=true` 每条完整记录 write_all 后调用 `sync_data`；false 仅 OS 缓存。两者都不是 exactly-once 投递或硬件/断电持久保证。**异步有界队列与计数口径：** 观察者在事件总线 `emit` 下只做预脱敏和 `try_send`，不执行磁盘 I/O、不等待 writer，队列满也不阻塞实时总线路径；容量 1024 的队列满时该条已脱敏记录被丢弃并累加 `dropped_capacity`。`dropped_capacity` 是 **producer queue-full 丢弃 + writer byte-cap 丢弃的总和**，两类丢弃在共享计数器的互斥区各自饱和累加，不会互相覆盖（不使用 `max` 合并）；`write_errors` 累计 **producer 观察到队列断开（Disconnected）+ writer 序列化/写盘失败**，同样累加而非覆盖；writer 序列化/写盘失败后该 journal 粘性 fail-stop，后续已接受记录不再写盘（不再重复计同一错误，也不计入容量丢弃）。`DurableAuditJournal::stats()`/`Host::audit_journal_stats()` 是 **flush fence**：先等待调用前已接受的记录经过 writer 队列处理；正常情况下记录会写盘或计入容量丢弃/错误，writer 进入 fail-stop 后排队尾记录不再写盘且不会重复计数，再在互斥锁下读取一致快照；`appended` 为本次句柄打开后成功落盘的记录数，`lines_on_disk`/`bytes_on_disk` 为文件累计行数与字节数。重复 `stats()` 与后续成功写入不会重复累加或抹掉已有计数，并发 producer 丢弃与 writer 丢弃各只计一次。`Host::audit_journal_path()` 提供路径；完整读回校验 API 供宿主/运维核对，trace 不自动读取 journal。**取舍与崩溃边界：** 以“异步有界队列 + 满则丢弃”换取 `emit` 不因慢盘阻塞、队列内存有界；代价是磁盘较慢或突发流量时可能丢记录（计入 `dropped_capacity`），且 stats 是尽力统计而非每条事件的持久凭证。崩溃可能留下尾部半行（writer 写盘中途）以及队列内已接受但尚未落盘的记录；下次 `open`/读回对尾部截断 fail-closed 拒绝，不自动截断/修复；已落盘的完整记录仍按 hash-chain/seq/schema 整文件校验。`fsync_each_record` 只降低已写记录丢失概率，不构成 exactly-once、断电安全或“已接受队列必落盘”的保证。

**PHASE52/Round120 读回硬化（格式仍 v1，旧合法 journal 兼容）。** `AuditRecord`、嵌套 `TriggerRef`、`AuditJournalLine`、`AuditJournalReadback` 均 `deny_unknown_fields`；缺必填字段、类型错误、record/trigger 内额外字段在反序列化即 fail-closed。hash/chain/seq 校验通过**之后**还必须通过同一 `AuditIndex` 投影语法的重验：`record.data` 必须是 object，key 只能是 `reason/error`（必须是 `reason_category` 闭集输出标签的成员：TABLE 全部类别加 `other`，包括 `not_offered/not_visible/not_wired/no_archive/not_found` 等下划线标签；不得把已存标签再送回 raw 分类器误判）、`outcome`（归类标识）、`path/paths`（归一化路径）、`stream/frame_ids/child_rounds`（<=64 个 u64）、`is_safe_number_bool_field`（bool 或整数，含 `step_ticket`）、`is_safe_token_field`（safe ASCII token），`step` 另有专用规则：接受 safe ASCII token 字符串（<=96 字节）或旧版 bool/整数，其余类型/超长/含空白或非 ASCII 文本投影时省略且读回拒绝；AnyMatching 的 `quarantine_reason` 另有专用四值闭集（uncertain/success_without_device_success/no_device_report/unconfirmed），投影时已归一（非法/非字符串原样丢弃，不会写盘），读回同样只接受四个合法 token；错误类型、任意/原始字符串、超限数组、未知 key、非白名单嵌套值一律拒绝，失败/配置变更派生标志必须与 kind/data 一致。即使攻击者手改 JSON 并重算匹配 SHA-256，也会因 nonconforming redacted record 被拒，读回不返回该记录且从不改写已有字节；这是结构/脱敏不变量校验，不证明记录真实或哈希密钥认证（unkeyed hash 仍仅防意外/无密钥篡改）。append 仍只写 `redact_event` 白名单投影，hashchain/fsync/默认 OFF/公开字段保持。`Host::open` 与 `read_audit_journal_bounded(path, max_bytes)` 按 configured `max_bytes` 在读取前拒绝超限文件并再次校验实际 bytes；独立 `read_audit_journal(path)` 不知道配置 cap，明确仅用等于配置上限最大值的硬界 `HARD_MAX_BYTES`=64MiB（超过硬界在读前拒绝）；小于配置上限的合法 v1 journal 行为不变。测试见 `kernel/tests/durable_audit_journal.rs`。


**只读审计 journal 操作者检查 CLI（PHASE53）。** `hr-host --audit-journal-check <existing-path> [--audit-journal-max-bytes N]` 是不启动 Host 的独立只读命令：不需要 `--config`，也不能与 `--config`/`--headless|--headed`/`--panel-port`/`--run-id`/`--self-test`/`--recovery-*` 混用（混用、缺路径、非法 N 等输出 typed `invalid_argument`，exit 2）。它仅对**显式已存在的本地文件**调用同一 `read_audit_journal_bounded(path, cap)` 做整文件验证（默认 `cap=HARD_MAX_BYTES=67108864`；可选 `--audit-journal-max-bytes` 必须为 1024..=67108864，且 cap 必须覆盖整个文件）；**绝不构造 Host、创建父目录/空文件、append、写、修复或截断**：missing 直接报错（不会生成合法空 journal，只有调用者自己已创建的空文件才是 valid count0），坏 JSON、tail 截断、中段空行、seq 断号/回滚、prev 断链、checksum 错、redaction/schema 不符、oversize/所选 cap 过低均 fail-closed 且文件字节/mtime 不变。成功时 stdout 一行 JSON 摘要：`hr-host: audit-journal-check {"read_only":true,"valid":true,"empty":bool,"count":N,"first_seq":1|null,"last_seq":N|null,"final_hash":"<64hex或空文件genesis zeros>","bytes":B,"max_bytes":cap,"hard_max_bytes":67108864,"format_version":1}`；不包含路径、record/data/原始事件、秘密或 base64。失败时 stderr typed JSON：`hr-host: audit-journal-check error {"read_only":true,"valid":false,"error":{"code":"...","message":"...","line":可选}}` 且 exit 2；code 为 `journal_missing`/`journal_unreadable`/`journal_oversize`/`journal_tail_truncated`/`journal_corrupt_json`/`journal_empty_line`/`journal_unsupported_version`/`journal_sequence`/`journal_hash_chain`/`journal_checksum`/`journal_record_schema`/`journal_invalid` 或参数 `invalid_argument`，错误信息只用固定类别文案、不回显文件路径或原始内容。此命令只证明 bounded readback 校验结果，不提供 authentication/恶意重写者证明；不改变既有 append-only/fsync 限制。实际进程回归见 `kernel/tests/audit_journal_cli.rs`（真实 Host writer 产物→独立 hr-host 进程 exit0 摘要/bytes/hash/mtime 不变；missing/invalid args/坏 JSON/tail/gap/tamper/cap 过低 nonzero typed stderr 且 bytes 不变）。

**只读审计 journal 脱敏事件分页 CLI（PHASE129/Round129）。** `hr-host --audit-journal-read <existing-path> [--audit-journal-after-seq N] [--audit-journal-limit M<=1000] [--audit-journal-max-bytes N]` 是 `--audit-journal-check` 之外的显式只读分页视图，不启动 Host、不需要 `--config`，与 `--audit-journal-check` **互斥**，也不能与 Host/config/recovery/self-test/audio/CLI 其他模式混用；`--audit-journal-after-seq`/`--audit-journal-limit` 只能配合 `--audit-journal-read`（否则 typed `invalid_argument` exit2）。它先对**显式已存在的本地文件**调用同一 `read_audit_journal_bounded(path, cap)` 做完整 bounded-fail-closed 读回（cap 默认 `HARD_MAX_BYTES=67108864`，可设 1024..=67108864 且必须覆盖整文件；缺失直接 `journal_missing`，绝不创建父目录/空文件、append/写/修复/截断；任何坏 JSON、tail 截断、空行、seq 断号、prev 断链、checksum 错、未知字段/非白名单重验错误、oversize/cap 过低都在输出前失败：exit2、stdout为空，stderr 为 typed `hr-host: audit-journal-read error {"read_only":true,"valid":false,"error":{"code":"...","message":"...","line":可选}}`，分类同 check 并返回 `invalid_argument`，不回显 path/raw/secret）。**只有全文件校验成功才分页**：条目以 `journal_seq > after_seq` 过滤（strictly greater，默认0），`limit` 默认1000且必须 1..=1000，`total` 是整文件已验证条目总数，`highwater` 是最高 `journal_seq`（空文件0），`more` 表示是否还有后续条目，`next_after_seq` 仅在 `more=true` 时为当前页最后 `journal_seq` 否则null，空页仍 valid；`after_seq>=highwater` 返回0条成功页。stdout 精确一行稳定 JSON：`hr-host: audit-journal-read {"read_only":true,"valid":true,"empty":bool,"format_version":1,"hard_max_bytes":67108864,"max_bytes":cap,"total":N,"highwater":H,"after_seq":A,"limit":L,"returned":R,"first_seq":...|null,"last_seq":...|null,"more":bool,"next_after_seq":...|null,"entries":[...]}`；每个 entry 正是该已验证行的公共结构 `{v,journal_seq,prev,record,hash}`，其中 `record` 是已重验白名单、已脱敏的 `AuditRecord` 公共字段与派生标记，不含 raw 原始事件/模型内容/args/api_key/before-after/未知字段，也不含 journal 路径。JSON 由 serde 序列化控制字符/换行，每页 stdout 必须仍是单行合法 JSON（原始事件里的换行/引号不会穿透）。读永不修改已有字节/mtime、不创建文件/旁路；empty 仅当调用者已显式建有合法空文件时 valid。只证明 bounded 读回/重验结果，不提供 HMAC/恶意重写者 authentication，不改既有 append-only/fsync 限制。旧 `--audit-journal-check` summary 与 `--audit-journal-max-bytes` check 用法保持兼容。实际进程测试见 `kernel/tests/audit_journal_read_cli.rs`（真实 Host writer journal→独立 hr-host 进程：页条目逐字段与 library validated entries 相同、分页覆盖全部无重无漏、after/limit/total/more/highwater边界、稳定 JSON/单行转义/无 raw/path/secret canary、空/越界/缺文件/非法参数/read+check互斥/未知字段重算hash/坏JSON/tail/gap/tamper/oversize/cap低/bytes/mtime/目录不变且失败 stdout 空、old check/help 保留；旧 `audit_journal_cli` 3/0 回归）。

**只读审计 journal 脱敏事件筛选（PHASE142/Round142）。** 在既有 `--audit-journal-read` 上增加可选且可组合（AND）的精确过滤：`--audit-journal-kind <exact-kind>`（只匹配已验证、已脱敏 `AuditRecord.kind` 的原文字面值；输入必须是非空、最多64字节的安全 ASCII token，语法同 kind 脱敏 token，不支持正则/glob/SQL/表达式/查询语言）、`--audit-journal-round <N>`（非负十进制数字解析为 u64，只匹配 `AuditRecord.round == Some(N)`，缺 round不匹配，0合法）与 `--audit-journal-failures-only`（布尔flag，只匹配 `AuditRecord.failure == true`，不匹配 false 或缺字段）。过滤只作用于已验证脱敏记录的 `kind/round/failure` 公共字段，不读取原始事件；没有 filter 时输出与游标语义逐字节保持旧样（不添加新字段）。任何 filter 仅能与 `--audit-journal-read` 一起使用；与 check/Host/config/recovery/selftest互斥，filters 单独出现/非法 kind或round/重复 flag/未知参数/布尔flag带值均 typed `invalid_argument` exit2 stdout空，且在读取 metadata/文件之前拒绝；无匹配不是错误。整文件 `read_audit_journal_bounded` 完整哈希链/schema/白名单重验仍先于任何过滤/输出：missing、corrupt、tamper、unknown、oversize/cap低等即使零匹配也 fail-closed、stdout空、bytes/mtime不变，不创建/写/修。带任一 filter 时成功输出在旧字段之外**仅增** `"filters":{"kind":<string|null>,"round":<u64|null>,"failures_only":bool}` 与 `"matched":M`；`total` 始终是整文件已验证条目总数，`matched` 是整文件满足 AND过滤的条目数（不受 after_seq影响），`empty` 仍是 total==0 的旧含义（不是 matched==0）；分页先取匹配流，再严格 `journal_seq > after_seq`、默认/上限 `limit` 1..=1000，`returned/first_seq/last_seq/more/next_after_seq` 仅基于匹配后本页及后续匹配条目（next 只在仍有后续匹配时非null）；零匹配是合法成功页（valid=true, returned=0, first/last=null, more=false, next=null, entries=[]），after 超过最后匹配亦为合法空页，不产生无进展游标/跳条/重复。输出仍只含已验证 AuditRecord 白名单/hash-chain元数据，不含journal路径/raw/secret；filter不是ACL/认证/SIEM。writer、格式v1、check摘要与既有 tests/help旧用法保持兼容；实际进程回归 `kernel/tests/audit_journal_read_cli.rs`。PHASE144 新增 `--audit-journal-trigger` 时 `filters` 的 `trigger` 仅作为额外 additive字段（见下段）；未给 trigger 的旧 filters 调用保持原 `filters` 对象/字节不变。

**只读审计 journal 精确 Trigger 人类标签筛选（PHASE144/Round144）。** 在既有 `--audit-journal-kind/--audit-journal-round/--audit-journal-failures-only` 上增加可选单个 `--audit-journal-trigger <label>`，只能与 `--audit-journal-read` 一起使用；可与旧三个 filters 任意 AND 组合，不能与 check/Host/config/recovery/self-test 混用。`<label>` 是 `obs::TriggerRef::label()` 的规范化**人类标签**，精确语法：ASCII `T` + positive canonical十进制 slot+1（`T1`, `T2`, ...；不允许前导0/空/超长/u64溢出）+ 可选 `.g`（仅 canonical十进制 g>=2，如 `T1.2`；`.0/.1/.01` 非法，因为 `label()` 对 generation<=1 省略后缀）。无 whitespace、regex、glob、范围、列表、表达式或查询语言；最长64字节。匹配语义是整文件验证后的 `entry.record.trigger.as_ref().map(|t| t.label()) == Some(requested)` 精确字面比较：`T1` 只匹配标签 `T1`，`T1.2` 只匹配第二/较后 generation，二者不混；**`trigger:null` 记录对任何请求 trigger 都永不匹配**；合法但未出现的 trigger（如 `T3`、`T999`、`T1.3`）是合法 zero-match页（valid=true, matched=0）。

**Label边界：** `TriggerRef::label()` **忽略 `kernel` 字段**，所以 `--audit-journal-trigger` 仍是人类可读的 label 筛选、不是跨 kernel 唯一身份：跨 kernel 的同 label 记录会被该 label-only flag 同时命中（旧行为保留）。若需要跨 kernel/精确世代数身份，使用下段 numeric `--audit-journal-trigger-kernel/--audit-journal-trigger-slot/--audit-journal-trigger-generation` flags 并按 AND 组合；label-only 调用语义/字节不变。无效/空/前导0/缺值/重复 `--audit-journal-trigger`、与 check/config/recovery/无 read 的冲突在读取 metadata/文件前 typed `invalid_argument` exit2、stdout空、不创建文件/不改 bytes/mtime；无效语法先于 missing判断。整文件 bounded read + hash链/schema/白名单脱敏重验仍先于过滤：即使给出合法匹配 trigger（或 zero-match），missing/corrupt/tamper/unknown/oversize/cap低也 fail-closed、stdout空、bytes/mtime不变。

**输出/分页兼容：** 无任何 filter 的旧输出逐字节不变；已有 `kind/round/failures-only`（且未给任何 trigger/numeric filter）时的 `filters` 对象键/字节与 schema 严格保持原样（不添加 `trigger:null` 等键）；**仅当调用者给 `--audit-journal-trigger`** 时，成功的 `filters` 在旧 `kind/round/failures_only` 三字段之外**额外 additive** `"trigger":"<label>"`（old fields values仍照旧，含 null；numeric flags 的 additive 键见下段，未给 numeric 时这些键不出现）。`total` 仍为整文件已验证条目数，`matched` 为整文件满足全部 AND过滤（含 trigger）的条目数且不受 after/limit影响；分页先取匹配流再 `journal_seq > after_seq`、`limit` 1..=1000，`returned/first_seq/last_seq/more/next_after_seq` 只基于匹配流；零匹配/after超过最后匹配是合法空页，不跳条/不重复/不产生无进展游标；匹配的 `entries` 仍是已验证脱敏 AuditRecord 白名单。输出不含 journal path/raw/secret；trigger filter 不是 ACL/认证/SIEM，也不改变 writer/格式v1/check摘要。实际进程回归见 `kernel/tests/audit_journal_read_cli.rs` Phase144 real-Host fixture（真实 T1、T2、T1.2 与 trigger:null 记录）。

**只读审计 journal 精确数字 Trigger 身份筛选（G-Integration-5）。** 在既有 `--audit-journal-trigger` 旁新增可选且可组合（AND）的 `--audit-journal-trigger-kernel <u64>`、`--audit-journal-trigger-slot <u64>`、`--audit-journal-trigger-generation <u64>`；每个最多一次，只能与 `--audit-journal-read` 一起使用（与 check/Host/config/recovery/self-test 冲突、filters 单独出现均读前 typed `invalid_argument` exit2、stdout空），可与旧 kind/round/failures-only、旧 label 及彼此任意 AND。输入语法同 `--audit-journal-round`：非空、仅 ASCII `0-9` 的非负十进制 u64（无符号 `+/-`、空白、小数、十六进制、下划线、列表、表达式或正则；前导0解析为同一数值；空/缺值/重复/溢出/非法值均读前拒绝且不回显值，不读 metadata/文件、不创建文件、不改 bytes/mtime）。语义直接比较已验证脱敏记录的 `AuditRecord.trigger` 公共字段 `TriggerRef { kernel, slot, generation }`：`kernel` 为原始 u64；`slot` 为 **0-based** 原始 handle slot（`T<n>` 对应 slot=`n-1`，不是 label 的 1-based 编号）；`generation` 为精确 u64（`label()` 对 generation<=1 省略后缀，`T1` 不代表 generation 只能为1；`T1.2` 对应 generation 2）。仅给出部分 numeric flags 时按已给字段精确 AND（例如仅 kernel 命中该 kernel 的所有 slot/generation；仅 slot 命中跨 kernel 的同一 slot；kernel+slot 命中该 slot 的全部 generation）；要构成完整 handle 三元组应当同时给全三者。**`trigger:null` 记录对任何 label/numeric trigger filter 永不匹配**；合法但未出现的值/三元组是 valid zero-match 页（不是错误）。与 `--audit-journal-trigger` 同时给出时先按旧 `label()` 语义再 AND 精确字段（例如 `T1`+kernel=K 命中 K 的 T1 而不含 T1.2；`T1`+generation=2 无匹配）。**输出/分页兼容：** 无 filter、旧 kind/round/failures-only、旧 label-only 的输出键/字节与 schema 逐字节保持原样；仅当调用者给 numeric flag 时，成功的 `filters` 才在旧字段之外**额外 additive** 所给字段对应的 `"trigger_kernel":<u64>` / `"trigger_slot":<u64>` / `"trigger_generation":<u64>`（只添加实际提供的键，未给不出现、绝不添加 null 占位；`trigger` 仍仅当给 label 时出现；`kind/round/failures_only` 值照旧）。`total` 仍为整文件已验证条目数；`matched` 为整文件满足全部 AND（含 numeric）的条目数、不受 after/limit影响；分页先取 numeric 精确匹配流再 `journal_seq > after_seq`、`limit` 1..=1000，`returned/first_seq/last_seq/more/next_after_seq` 只基于匹配流，零匹配/after 超过最后匹配仍是合法空页。整文件 `read_audit_journal_bounded` 哈希链/schema/白名单重验仍先于任何 numeric 过滤：missing/corrupt/tamper/oversize/cap低即使带合法 numeric（或零匹配）也 fail-closed、stdout空、bytes/mtime不变、不创建/写/修。numeric filter 不是 ACL/认证/SIEM，也不改变 writer/格式v1/check摘要。实际进程回归见 `kernel/tests/audit_journal_read_cli.rs` 的 `g_integration_5_*`（两个真实 Host writer 顺序写同一 journal 形成跨 kernel 同 label 的 T1/T1.2/T2、旧 label-only 兼容、负例/零匹配/AND/分页、bad numeric/重复/冲突/整文件验证先于过滤）。

## 4. 汇聚投影

`Projection::apply` 把事件折成面板需要的视图，`summary()` 输出一份可序列化的汇总。

| 视图 | 含义 |
|---|---|
| `triggers` | 每个 Trigger 的当前视图（保留每个 `(kernel, slot)` 的最新代际，另加默认配置下最多 256 个旧代际视图；`max_rounds > 256` 时以 `max(256, max_rounds)` 为界，见下）：标签、状态、配置版本、来源、发射数、预卷数、轮次、在途数、下次到期、最近错误、结束原因、创建与更新时刻 |
| `rounds` | 每轮时间线：开始、组装完成、首 token、首动作、提交、结束或中止、结果、取消原因、分支、直属/派生效果数与合计、root/parent/origin/invocation/step/via |
| `effects` | 效果记录：键、轮次（宏派生素材为 null）、Trigger、动作、状态、排队/派发/提交时刻、原因，以及 origin、derived、root_round、parent_round、invocation、step、step_ticket、stream、ticket；面板按直属轮次或直接父轮显示分支 |
| `grants` | 授权变更：持有者、动词、路径、级别、动作、来源、是否级联 |
| `config_changes` | 配置变更前后：版本、操作者（`actor` 或 `from`）、字段路径与 `before`/`after` |
| `admission` | 准入等待与拒绝：次数、累计与最长等待、最近原因、最近记录 |
| `frames` | 帧统计：每个 feed 的采集数、丢弃、选中、缺帧、首末时刻、实际帧率、最近丢帧原因，以及合计 |
| `programs` | 程序队列：在队条目（排队深度、运行数）与最近结束条目 |
| `cancellations` | 取消原因：轮次中止与程序取消，按时间排序 |
| `estop` | 紧急停止次数与最近一次的时刻、来源、原因 |
| `counts` | 事件与各类计数；除 `counts.triggers` 为当前保留的 Trigger 视图数（等于 `summary.triggers.len()`，受触发器代际保留规则影响，不是累计代际数）外，其余计数不受保留窗口影响 |

定义要点：

- 在途数 = 已 `round.started` 且尚未 `round.finished`/`round.aborted` 的轮次数。
- `next_due_us` 取自最近一次带该字段的 `trigger.*` 事件；`trigger.finished` 会清空它。
- Trigger 代际视图分两类计数：**每个 `(kernel, slot)` 的最新代际始终保留**，不占历史上限（合法 `kernel.slots` 为 1..=1024，单 kernel 最多 1024 个最新代际视图）；**非最新旧代际**共享固定上限 **256**（`projection.rs` 内部常量 `MAX_TRIGGER_HISTORY`，不属于 `ProjectionConfig`）。插入旧代际前按 FIFO 淘汰未受保护的旧视图（优先已结束/终态代际，其次最旧未终态代际）；**绝不淘汰仍被开放轮次引用（`open_rounds`，即计入 `inflight`）的代际，也绝不淘汰任何 `(kernel, slot)` 的最新代际**。若 256 个旧代际已满且全部受保护，只跳过该旧代际的新视图插入，最新代际的插入与已有视图的事件更新都不受影响（不会因保留视图全受保护而丢弃新 slot 的最新代际）。真实上界：单 kernel 且 `max_rounds <= 256`（默认 256）时最多 `1024 + 256 = 1280` 个视图；若 `ProjectionConfig.max_rounds > 256`，受开放轮次保护的非最新代际可超过 256，旧代际部分以 `max(256, max_rounds)` 为界；同一投影若含 K 个不同 kernel（真实 Host 投影只有一个 kernel），每个 kernel 各至多 1024 个最新代际，旧代际 256 个由所有 kernel 共享，合法事件下的上界为 `1024*K + max(256, max_rounds)`。合法事件每个 kernel 的 slot 落在 0..=1023（`kernel.slots` 为 1..=1024）；`Projection` 本身不校验伪造的 slot/kernel，直接注入不受限的不同 `(kernel, slot)` 时每个仍各保留一个最新代际视图。合法事件下始终有 `summary.triggers.len() == counts.triggers` 且不超过上述上界。
- 轮次、效果、授权、配置变更、准入记录、取消记录、程序条目与时延样本都有保留上限（`ProjectionConfig`，默认 256 / 512 / 256 / 128 / 128 / 128 / 256 / 4096，feed 上限 64，超出的 feed 归入 `other`）。计数与指标的分母不受影响（`counts.triggers` 为保留视图数，见上）。
- `gaps` 记录环形缓冲淘汰、投影没读到的事件数（`note_gap`）。`dropped` 由传输层填入总线计数。
- `summary` 的键集合固定，见 `browser/panel.test.mjs` 的 `SUMMARY_KEYS` 与 `kernel/tests/obs.rs`。

## 5. 指标口径

设已折事件中 `at_us` 的最小值为 `first`、最大值为 `last`，墙钟 `wall_us = last - first`（事件不足或相同则为 0）。

| 指标 | 口径 |
|---|---|
| 操作频率 | `action_rate_per_s = 成功提交的点击与填入数 × 1e6 / wall_us` |
| 决策频率 | `decision_rate_per_s = round.started 事件数 × 1e6 / wall_us` |
| 首 token 时延 | 每个 `round.first_token` 一个样本：`at_us − 该轮 round.started.at_us` |
| 首动作时延 | 每个 `round.first_action` 一个样本：`at_us − 该轮 round.started.at_us` |
| 设备提交时延 | 每个有派发记录的 `effect.applied` 贡献一个样本，计算为 `at_us − 该效果 effect.dispatched.at_us` |
| 分位 | 最近秩：样本升序排序后取第 `max(1, ceil(p% × n))` 个；p50/p90/p99，另给 `count`、`min`、`max` |
| 实际帧率 | 每个 feed：`(采集数 − 1) × 1e6 / (末帧 at_us − 首帧 at_us)`，采集数不足 2 或跨度为 0 时为 0；合计为各 feed 之和 |

`LatencyReport` 按 `(at_us, seq)` 排序。`first_effect_queue_us` 取首次派发与该效果入队的时差。`device_ack_us` 取首个带设备票据或同一 `(round, effect_id)` 派发记录的直属 `effect.applied` 回执。旧日志缺票据时仍可按效果配对。`to_device_ack_us` 从轮次开始计时，`first_device_commit_us` 从该回执对应的派发计时。若日志截断，仅保留了带票回执，确认时刻仍有效，派发到确认的时长留空。其他效果的时间不参与补值。

“成功提交”指收到 `effect.applied`，且 `op` 属于 `click`、`dblclick`、`fill`。被拒绝、不确定或尚未确认的效果不计入。`round.started` 事件数即决策轮数（每轮恰好一个）。分位用整数运算计算，Rust 与 JavaScript 两侧结果逐位一致。样本取自保留窗口（`max_samples`）。

`kernel/tests/obs.rs` 与 `browser/panel.test.mjs` 使用同一份夹具，手算期望值为：墙钟 2 000 000 µs；操作 3 次、轮数 4；操作频率 1.5 次/秒、决策频率 2.0 Hz；首 token 分位 min 100 000 / p50 150 000 / p90 400 000 / p99 400 000 µs；首动作 min 150 000 / p50 200 000 / p90 450 000 µs；设备提交 min 5 000 / p50 10 000 / p90 15 000 µs；帧率合计 15（`screen` 10、`cursor` 5）。

## 6. JSONL 落盘

`JsonlSink` 每行写一个事件 JSON 对象，由后台线程经 `BufWriter` 批量写入。

- 生产者调用 `write(&event)`，只把事件放进有界队列，永不阻塞；队列已满或已关闭时丢弃该事件并计入 `dropped`，返回 `false`。
- 队列排空或累计到 `flush_every` 条时 flush；`flush()` 阻塞直到落盘；`close()`（以及 `Drop`）flush 并等待线程退出。
- 当前文件加上下一行会超过 `max_file_bytes` 时轮转：`path` → `path.1`，`path.1` → `path.2`，依此类推，最多保留 `max_backups` 份，更旧的删除；`max_backups = 0` 时直接丢弃旧文件。
- **轮转失败绝不丢数据**：备份槽被占用（例如 Windows 上备份文件被其它进程独占打开）或任何一次 rename 失败时，轮转被放弃，当前文件**不截断、继续追加**，失败计入 `rotation_failures`（同时计入 `errors`），下一条事件再次尝试。`stats()` 返回 `written`、`dropped`、`rotations`、`rotation_failures`、`bytes`、`errors`。
- **瞬时打开/重开失败可恢复**：轮转失败后重开当前文件失败，或轮转成功但创建新当前文件失败时，`out=None` 不是终态；之后每条事件先按 append 重开（不截断，按文件现有 metadata 校准 `size`），成功即继续写入。重开仍失败时该事件计入 `dropped` 并计入 `errors`，下一条事件再次重试；只有显式 `close()` 是终态。恢复后的写入不增加 `dropped`，已有行保持原样。
- `SinkPump::start(bus, sink)` 用一个线程把总线事件写入 sink；`stop()` 在**入口**先发布该次停机的唯一绝对截止点（`now + 5 s`），再置停机标记并 join 泵线程，最后由调用方排空一次游标，因此 **停止前发出的事件全部写入**（只要环形缓冲仍保留它们）。队列满时不再用 `try_send` 丢弃，而是等待空位：泵线程停机期消费到的事件与 join 后的最终排空**共用入口设定的同一截止点**，join 不会新建第二个等待窗口，所以一次 `stop()` 的整体等待预算约 5 s（等待以 1 ms 粒度轮询，实际返回最多超出截止点约一个轮询周期；空转泵线程停在 50 ms `next_timeout` 中时的 join 等待也包含在同一预算内）。sink 已 `close`（包括显式关闭）或 writer 线程已退出/断开时立即失败并计入 `dropped`，不会挂死。普通运行期 `write`/`write_owned` 仍保持非阻塞，队列满时丢弃并计入 `dropped`。sink 自己的 `close` 负责落盘。

**跨运行追加、序号重置与 manifest 范围：** 默认 `obs/events.jsonl` 是**跨宿主运行追加**的文件；同一配置多次启动会在同一个文件里留下多个 `host.started`（各自带 `--run-id` 或自动生成的 `run_id`），每个新宿主进程的 JSONL `seq` 从 1 重新计数。轮转只在当前文件将超过 `max_file_bytes` 时按 §6 规则备份到 `events.jsonl.1` 等；不会因为新进程自动清空或按 run 拆分。审计一次运行必须按 `host.started.run_id` 分组（每个 run 内再按 `seq` 排序），不能把整个文件的行数/最后序号当作一次运行。与默认 JSONL 配套的 `obs/events.jsonl.manifest.json` 由宿主的观察 sink 生成，**只描述最近一次宿主运行**（单份清单覆盖更新，不累积历史 run 列表）；宿主摘要打印的 manifest 路径也只指最近一次运行。历史运行数据仍在追加的 `events.jsonl` 及轮转备份中。manifest 只记录**最新一次运行的元数据**：`run_id`、`pid`、`host_version`、`features`、`target_os`、`target_arch`、`started_unix_ms`、`clock`、`config_path`、`config_fnv1a64`、`jsonl`、`panel`、`argv`；它不包含事件计数、历史 run 列表或全文件范围，不能替代对 `events.jsonl` 按 `run_id` 分组的计数/范围核对。面板的 `/summary` 与 `/events` 读取的是当前宿主进程内存总线的投影，不读取历史追加文件；新进程的投影/序号也从启动初值开始。面板端口开始监听时立即请求 `/summary` 可能得到空投影（`seq=0`、`events=[]`），需等到设备/adapter 观测到场景并发生首轮后才有数据（通常数秒内；可按 `/events?since=0` 轮询到出现事件，或直接看 JSONL 的 `host.started` 与后续事件）。

## 7. 面板接口

`PanelServer` 用标准库 `TcpListener` 实现最小 HTTP/1.1，只绑定回环地址：默认 `127.0.0.1:17391`（`DEFAULT_PANEL_PORT`，端口 0 表示让系统分配）。`bind_addr` / `bind_with` 接受回环地址、拒绝非回环地址（`InvalidInput`）；`url()` 使用实际绑定地址与系统分配后的端口（IPv6 以方括号形式输出）。服务不读文件系统、不调用模型、不控制设备、不提供 Reset。

`GET /` 的页面在编译期用 `include_str!` 内嵌 `browser/panel.html`，宿主二进制自带面板；`bind_with` 的 `page` 字段可以覆盖它，`projection` 字段可以让面板与宿主共用同一个投影。

| 请求 | 响应 |
|---|---|
| `GET /` | `200 text/html`，内嵌的 `browser/panel.html` |
| `GET /summary[?raw=1]` | `200 application/json`，第 4 节的汇总（先折入总线新事件，`dropped` 取总线计数） |
| `GET /events?since=N[&raw=1]` | `200 application/json`：`{"since","latest","dropped","raw","events"}`（对象信封，不是裸数组），`events` 为 `seq > N` 的保留事件；`since` 缺省或为空串按 0 处理，无法解析时 `400` |
| `POST /estop` | `200 {"ok":true}`，见第 8 节 |
| 已知路径的其它方法 | `405`，带 `Allow` 头 |
| 其它路径 | `404` |

约束：

- 目录穿越：服务端不读取任何文件；请求路径（含百分号解码后）出现 `..` 段即 `404`。
- 防 DNS 重绑定：`Host` 必须是实际绑定回环 IP 的字面量（如 `127.0.0.1:<端口>`、`127.0.0.2:<端口>` 或 IPv6 的 `[::1]:<端口>`）或回环绑定下的 `localhost:<端口>`，端口必须一致，否则 `403`；缺 `Host` 返回 `400`。
- 响应头固定带 `Connection: close`、`Cache-Control: no-store`、`X-Content-Type-Options: nosniff` 与严格 CSP（`default-src 'none'`），不返回任何 CORS 头。
- 请求行上限 8 KiB，超出返回 `414`；头部累计 16 KiB、最多 64 条，超出返回 `400`；请求体上限 64 KiB，超出返回 `413`。请求体在应答之前读完，`Expect: 100-continue` 会得到 `100 Continue`；**早拒路径在应答后还会继续读完客户端已发的数据再关闭**（排空总墙钟预算为 1 s 与该连接剩余期限的较小者，从进入排空时一次性算定绝对截止点；每次读取只等待剩余时间、读后复查截止点，逐小块发送不能重置预算；最多丢弃 256 KiB，客户端关闭即提前结束），避免连接重置；连接槽位在排空开始前已经释放，不占用请求/急停槽。连接池已满的拒绝应答与尾随排空移到 accept 循环外的有界慢速车道异步执行，其尾随排空同样使用一次性绝对截止点（进入时取 200 ms 与配置的较小者，逐块发送不会延长），因此客户端无法通过 trickle 拖延 accept 循环与后续急停接入；慢速车道满额时未分类连接得到非阻塞写入的快速 `503`（best-effort、不再排空；即使 control 槽空闲，也包括尚未在首次 peek 中出现完整 `POST /estop` 前缀的急停连接）。
- 每个连接一个线程并有总时限（默认 10 秒，`connection_deadline`），超时返回 `408`。普通连接与紧急停止**分开计数**，总上限 = 普通 16 + 控制 4（`max_connections` 与 `max_control_connections`）：accept 时先不阻塞地偷看请求行来判断类别（已完整到达的 `POST /estop` 前缀立即进入独立控制槽）；普通池已满而连接还没发数据时，该连接被交给有界慢速车道（最多 8 个并发任务）异步等待其最多 250 ms 亮明身份再决定是否拒绝；控制槽短暂占满时的 250 ms 等待同样在慢速车道中完成。accept 循环自身永不等待客户端或睡眠，因此静默连接、拒绝排空与槽等待都不能放大后续急停的接入延迟。慢速车道满额时新任务以非阻塞写回 `503`（best-effort，不保证排水）：此时未分类连接一律快速 `503`，**包括尚未出现完整 `POST /estop` 前缀的急停连接，且即使 control 槽空闲**；已完整到达的 `POST /estop` 前缀在首次 peek 即直接进入独立控制槽，不占慢速车道名额，不受其饱和影响。
- 面板只绑定回环，但**原始事件 `data` 可能含模型输出与页面文本**：默认响应只发送投影读取的结构化字段（`EVENT_DATA_FIELDS` 白名单，含 `actor`/`from` 等操作者字段，配置变更只留 `path`），`/summary` 默认去掉配置变更的 `before`/`after`；只有请求带 `raw=1` 才发送完整 `data` 与前后值。生产者契约要求 `data` 不放密钥。
- **默认视图不显示配置变更的前后值**：审计 D15 要求的“配置变更前后”通过面板的「显示原始数据」开关（即 `raw=1`）查看；默认视图仍显示谁改的（操作者）与授权来源。

面板前端每秒同时请求 `/summary` 与 `/events?since=<游标>`，把增量事件折进客户端投影后渲染 Trigger 表、轮次时间线、效果（含所属分支）、帧统计（含丢帧原因）、授权、配置变更、准入、程序队列、取消原因、紧急停止与时延分位。事件缓冲发生回卷（`dropped > 0`、投影有缺口或宿主序号领先）时改用宿主汇总渲染并提示。页面默认不显示原始事件与配置前后值；勾选「显示原始数据」后改为请求 `raw=1` 并重建客户端视图。页面不含任何外网资源，投影与渲染逻辑内联在 `browser/panel.html` 的 `<script id="hrt-core">` 中，由 `browser/panel.test.mjs` 直接加载校验。

## 8. 紧急停止语义

- `POST /estop` 必须带 `X-HRt-Estop` 头。**理由**：面板只绑回环，但回环 HTTP 端点可被任意网页用简单请求 POST；自定义头使请求不再是简单请求，浏览器必须先发预检，而本服务不回答预检（`OPTIONS` 返回 `405` 且没有 CORS 头），跨源页面因此无法触发；`Host` 校验再挡住 DNS 重绑定。
- **每个被接受的请求恰好触发一次宿主回调** `EstopHandler`，参数为 `EstopRequest { reason, source: "panel", remote }`。`reason` 取请求体 JSON 的 `reason` 字段（截断到 256 字符），无法解析时为 `panel`。缺 `X-HRt-Estop` 头的请求返回 `403` 且**不触发**回调；其它方法返回 `405`。
- 紧停路径不持有投影锁，不排在 `/summary` 的折叠之后；它有独立的连接名额，不会被普通请求占用。**边界例外**：若 accept 后的首次非阻塞 peek 尚未看到完整 `POST /estop` 前缀，而此时普通池已满且有界慢速车道（最多 8 个并发任务）也已满，该未分类连接会在进入分类前立即收到非阻塞 `503`（best-effort、不排空），即使 control 槽空闲；只有首次 peek 已完整看到的 `POST /estop` 前缀才直接进入独立 control 槽并避开慢速车道饱和。
- 面板只请求宿主停止；已发生的物理动作不可回滚，状态不确定的动作不自动重放（ARCHITECTURE I7）。宿主收到回调后如何停、停到什么范围，由宿主决定。
- **设备适配器物理释放归属：** `browser/adapter.mjs` 把显式 `release`、动作自身的 key/button up、被中断动作清理、`estop` 与 shutdown 的所有物理释放串行在同一条只排序释放的队列中（绝不排在运行中的 act/长按睡眠之后）；`estop` 到达时仍立即 latch 并中止当前动作。每个仍按下的键/按钮只能由一个释放调用实际上抬并报告：先到的释放（例如轮次清理的显式 `release`）完成后，稍后的 `estop` 若发现已无按下项，必须诚实报告 `released nothing` / 空 `released` 清单，不得把已被前一路径抬起的键再算作 estop 释放；同一键/按钮不会因竞态重复发出 keyup/mouseup（真实页面只出现一次 keyup）。浏览器 up 调用失败时仍保留 held 项以便后续释放重试；释放队列绝不延长或绕过 estop 的停止 latch。

## 9. 生产者须知

事件由宿主各模块产生（不在本任务范围）。生产者按第 2 节的字段名发事件：

- 轮次事件必须带 `round`，**效果事件必须带 `round` 与 `effect_id`、`op`**，`at_us` 由宿主时钟注入。
- `data` 不得放密钥；默认视图只发送白名单字段，原始 `data` 仅在 `raw=1` 时发送，但仍会被写入 JSONL。
- 字段名不一致时投影会退化为“只计数”，不会报错。
