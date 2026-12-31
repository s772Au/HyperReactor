# KERNEL.md —— 内核触发与管理 API 现状

本文说明 `kernel` crate 里触发层与管理语言（tg）目前接到了什么、怎么用、边界在哪。契约本身（权限对象、tg 文法、归约器、版本化配置）见 `CONTRACT.md`；架构约定见 `ARCHITECTURE.md`。本文只写代码现状，不写计划。

## 1. 两类槽位

一个槽位（slot）要么是**契约实例**，要么是**旧实例**，二者互斥：

| | 契约实例 | 旧实例 |
|---|---|---|
| 配置 | `Arc<TriggerConfig>`（`Kernel::config`） | `ScheduleState` + `Trigger` |
| 注册 | `Host::register` / `Kernel::register_config` | `register_trigger` / `register_in_ring` / `register_executor` |
| 发射 | `Kernel::ready` + `trigger` | `Harness::ready` 的旧循环 |
| 状态 | `Kernel::state`（`TriggerState`） | 由 `ScheduleState` 推导 |

运行中通过 `Host::register` 加载模型 Trigger 时，内核先检查槽位、权限和准入条件。若已接入归档，宿主在发布实例前保存初始前缀。保存失败返回 `RegisterError::Archive`，不占用槽位、订阅或保留通道，也不发出创建事件。修复归档后可在同一槽位重试。用 `cargo test --offline --locked --manifest-path kernel/Cargo.toml --features sqlite --test trigger_wiring -- a_failed_live_mount_` 验证长任务仍在输出时的加载失败、重试及两轮完成顺序。

`Host::register_planned` 在普通注册后还会应用管理和宏策略。若这一步拒绝了嵌入方提供的计划，宿主当场撤回本次取得的实例，释放它占有的语音通道或临时额度。调用方可以在下一次 `step` 前重试。已经产生的创建和撤销事件仍可观察，旧实例的创建事件不会重新申请额度。其他实例的绑定和临时额度到期时间保持不变。

### 成组装载

[`Host::register_planned_group`](../kernel/src/host/registration.rs) 接收已准备好的 `PlannedTrigger` 切片，按传入顺序返回句柄。错误中的下标从零开始，指向这个切片。调用方负责先准备程序版本，整组注册成功后再按原计划发放授权。此调用不会自动发放根授权或启动程序。

- `GroupSubscriptions::Shared` 保留原来的多播行为。
- `GroupSubscriptions::RejectOverlap` 在占用任何槽位前检查同组及现有实例的外部通道、命名信号和条件。同类名称相同或一方为 `*` 时拒绝。检查包括暂停的订阅和已接受但等待生效的编辑，跳过仅按句柄调用的信号端点以及已失去发射权的实例。后续编辑和装载仍可改变订阅关系。
- 任一成员注册失败时，宿主逆序撤回本次已取得的实例，保留无关任务。成员之间没有调度步骤。已分配的代号、生命周期事件和已保存的初始前缀不会回滚。

要一次安装自包含的静态组合并应用配置里的 `root_grants`，可用 `Host::install_static_group(&plans, subscriptions, now)`。它先校验各成员是静态实例，配置名与槽位相符，授权两端也都在此次切片中。然后复用上述组注册，按配置顺序调用 `allow_root`。返回的句柄按传入顺序排列，即使槽位已经重用，也通过本次取得的句柄解析组内引用。

任一授权失败时，先逆序撤回本次尝试的授权，再释放本组的注册和准入名额。错误指出声明授权的计划下标和该计划内的授权下标。上述生命周期和初始前缀记录仍保留。需要等待托管程序版本或跨组授权的调用方继续使用原分步流程。可运行 `cargo test --locked --manifest-path kernel/Cargo.toml --example duplex_intent` 检查失败后的语音名额回收和立即重装。

[组合示例](../kernel/examples/composable_harness.rs)一起装载程序转发器和模型监听器。[意图示例](../kernel/examples/duplex_intent/main.rs)使用同一个接口装载长任务和语音入口。

### 成组卸载

可信宿主保留装载返回的句柄，卸载时调用 `host.retire_group(&handles)`。调用方决定成员范围。方法先检查整个切片。若句柄的内核 ID 不同、代次已过、句柄重复，或实例未配置、已终结，返回 `GroupRetirementError`，指出从零开始的下标，本次调用不撤销任何成员。暂停中的成员可以卸载。空切片直接成功。

从检查点恢复时，内核会沿用保存的 ID。如果槽位和代次也一致，原句柄可能仍然有效。

检查通过后，宿主按切片逆序撤销本组成员的全部权限，中间不调度。各工作线程可能分别看见取消请求。调用方仍需推进宿主，等待在途程序和模型回合结束并收取回执。在途成员可能仍占用槽位。组合示例验证了旧程序退出前重装会被拒绝，独立的长任务仍可继续。

`Harness::ready` 先跑旧槽位，再跑 `Kernel::ready`，所以旧测试里 `pop()` 的顺序不变。`Harness::deadline` 两类槽位都算；契约槽位在 `awaiting`（暂存）时只报到期时间，不报下一时隙；被 `stop fire` 停掉发射的实例只报到期时间。

## 2. 管理语言：`Harness::tg`

`Harness::tg(t, line, now)` 与 `tg_call` 的流程：

1. 时钟只能前进。调用者必须可执行，并持有 FIRE 位；被 `stop fire` 停掉发射的实例，它**在途的那一轮**仍可执行命令。
2. **暴露判定最先做**，按原始行（不论多长）：Ring 2 只认 `+` / `Tn+`，未开管理的旧 Ring 1 同样；其余一律 ring 错误。旧写法（`grant … @text`、`macro` / `policy`、`ms` / `text` / `effort` 键）也受这一条约束。之后才是行长上限：超长返回 `Error::TooLong`。
3. **收编**（adopt）时，`Harness` 为在役实例建立版本化配置（`ConfigStore`）。首次接入一个代次时，只为从未授予的基础自身权限发放 `use` 授权并报告 `GrantChanged`。首次命令前已收回的授权也保持撤销。宿主直接调用 `replace_config` 后，下一次 tg 以内核为准更新配置，保留该代次的授权和撤权记录。宿主仍可显式重新授权。
4. 旧写法映射 → `contract::tg::parse` → **创建类命令的预检**（见 §2.1）→ `contract::manage::apply` → 执行返回的效果 → 回执。
5. **版本以内核为准**：`get` 报告内核的最新版本（含挂起的替换）；`"v"` 按内核版本比较，命中后翻译成归约器存储的版本；安装用内核的下一个版本；事件里的版本也改写成内核版本，实例已消失时（`delete`、`stop`、`reincarnate` 的旧代）用命令到达时的内核版本。
   宿主直接提交的替换也遵循这条规则。排空期间，`get` 的 `config` 返回最新版本中允许读取的字段，`state.version` 仍是当前运行版本。后续增量编辑从最新配置开始，只覆盖本次获准写入的字段，旧轮继续使用发射时的配置。
6. **失败不留痕**：调用归约器之前对权限存储做快照（`PermStore::snapshot`）。效果分两段执行：先全部校验（内核 `can_adopt` / `can_reincarnate` / `check_replacement`、配方绑定），后统一提交；提交段只调用不会失败的入口（`install_instance`、`commit_reincarnate`、`commit_replacement`），没有任何可失败的步骤。任何一步失败都恢复配置表与权限快照，内核侧此时还没有被改动，事件也还没有入队。

`schema()` 由 `tg::COMMANDS` 与 `Exposure::grammar()` 生成。

### 2.1 创建类命令的预检

`new` / `copy` / `reincarnate` 在调用归约器之前，宿主先做**权限判定**，与归约器同一顺序、同一组权限：`new` 要锚点主体上的 `new`（`self` 还要 `commit`），`copy` 要源上的 `read` / `new` / `copy`，`reincarnate` 要目标上的 `reincarnate` 以及补丁写到的每个叶子（三个 identity 字段除外）上的 `write`。没有权限时一律返回 `Denied`，不看目标是否存在、是什么 Ring、有没有在途轮次，锚点合法与否也一样。之后宿主把候选配置算出来（`contract::apply_patch`，与归约器同一函数），并核对：

| 预检 | 失败时 |
|---|---|
| 锚点可解析，锚点实例有配方（`new base` / `self` 用本轮快照；`copy Tn` 用 Tn 自己的配方） | `Denied` |
| 节点锚点（`C<id>` / `node:<id>`）存在、Ring 方向允许、调用者能读该节点与前缀里的每个节点（见 §2.1.1） | `Denied` |
| 候选配置能绑到该前缀：协议一致、Offer 合规、采集 Feed id 不越界 | `Invalid` |
| Ring 方向：调用者的 Ring 能管理目标的 Ring | `Denied` |
| 有空闲槽位（且没有授权还指着那个 id）；`reincarnate` 还要旧代没有别的在途轮次 | `Capacity` |
| `validate_at`、目标已安装且函数存在、策略不超过函数上限、准入 `fits`（替换场景排除旧槽负载）、新配置首个时隙早于到期 | `Capacity` |

归约器内部的 `admits` 用同一条规则（`Kernel::can_admit`，创建场景带 `fresh`），内核的 `can_adopt` 与 `can_reincarnate` 在改动任何东西之前再查一遍。

**前缀由命令锚点决定**：`new base` / `new self` 用发出命令的那一轮的快照，`new Tn` 与 `copy Tn` 用 Tn 当前绑定的配方。补丁里改写 `context.anchor` 只改配置里记的锚点，不改绑定的前缀，两条路径规则相同。唯一的例外是节点锚点：`copy` / `reincarnate` 的配置写节点锚点时前缀换成节点前缀，继承的前缀派生自节点时要过授权，见 §2.1.1。

### 2.1.1 历史节点锚点（`C<id>` / `node:<id>`）

`Harness` 可以挂一个归档（`Harness::set_archive(Some(Archive))`，`sqlite` 特性；`archive()` / `archive_mut()` 取用）。挂上之后，`new C<id>`、`new node:<id>`、`copy` 与 `reincarnate` 的候选配置里写着节点锚点的、以及 `set Tn {"context":{"anchor":"node:<id>"}}`，都走同一套解析与授权。没有归档时节点锚点一律拒绝，与从前一样返回 `Denied`。

**解析与授权**（只读归档；被拒时不绑定、不产生契约事件、不改权限存储、不写归档）：

| 步骤 | 拒绝原因 |
|---|---|
| 节点存在于归档；`node:` 后面不是数字的按不存在处理 | `NotFound` |
| 调用者的 Ring 能管理节点提交时的 Ring（`may_manage`；宿主保存的根没有 Ring 标签，不受限） | `Ring` |
| 调用者按 T-C1 的 ACL 能不限字段地读该节点，**以及前缀里的每个节点**（`Scope::Node` 读，或覆盖它的 `Scope::Branch` 读；清除级别按调用者的 `clearance`，由 `Harness::set_clearance` 设定，默认 0） | `Denied` |

调用者的归档身份是 `(harness::id(句柄), Ring, clearance)`。宿主根（`Harness::host_prefix`）以 `Principal::host()` 行事，不受授权与 Ring 约束。前缀含祖先节点的项，所以只授节点本身不够：祖先节点也要在授权范围内，否则前缀会把未获准的节点交给调用者；限字段的读授权不算。

**节点派生的前缀换手也要授权**：`new Tn` / `copy Tn` / `reincarnate Tn` 继承来源的前缀时（`copy` 的配置自己点名节点时按直接锚定处理，不继承），创建者必须通过与直接锚定相同的链式读授权，否则整条命令以 `permission` 拒绝、世界不变。前缀的来源有三种，**每一种都要通过**，不能只查其中一个：

1. 配方记的来源节点（`Recipe::anchor_node`：锚定或继承时记下，随前缀推进保留）——查该节点与它之前的每个节点；
2. 配置里的节点锚点文本——同上；
3. 前缀在归档里的谱系：前缀链上由本归档保存或载入的节点（`Archive::key()` 与 `CachePoint` 上的存档标记对应）——没有可点名的锚定节点，只查链上的每个节点，诊断里的 `anchor` 是链上最新的节点。这一条让宿主用 `retarget_prompt` 从归档重装同一前缀后来源不丢；`retarget_prompt_from(h, point, Some(n))` 传入的 `n` 按第 1 条查，同时仍按本条查前缀的实际谱系。

三者都没有时它不算节点派生。宿主从节点重装一条归档无法自证的前缀（例如尚未保存的裁剪根，或另一个归档）时，必须用 `Kernel::retarget_prompt_from(h, point, Some(节点号))` 传入来源节点；**漏传按"非派生"处理**，`new Tn` / `copy Tn` / `reincarnate Tn` 不再做归档授权检查。`new base` / `new self` 传递的是发出命令那一轮自己的上下文，规则不变。

**写法**：`C003` 与 `C3` 是同一个节点，`node:007` 与 `node:7` 也是；`set` 停放前缀时记的是配置里的原文，所以带前导零的写法同样生效。`C` 后面是数字但超出节点号范围（大于 `i64::MAX`，如 `C9223372036854775808`）的写法没有归档能对上，`set` / `new` / `copy` / `reincarnate` 与 `Harness::host_prefix` 一律以 `invalid` 拒绝，世界不变。

**前缀绑定**：前缀是该节点之前的上下文，按归档记录的顺序（`parent` 链，从根到该节点的父节点）。节点没有父节点时（宿主根、编辑结果这类自包含节点），它自己的项就是全部上下文，前缀就是该节点。不裁剪时前缀就是归档自己的链：后续提交成为该节点的兄弟（自包含节点则是它的子节点），是一条新谱系，不改原节点、不改任何已有前缀。配置里 `context.anchor` 记的是锚点文本。

**按累计量回溯**：预算 = 候选配置的 `context.rewind_gate`（`tokens` / `bytes` / `turns`，至多一项）。累计量按 T-B1 的规则计（`budget::estimate` 的段成本；`bytes` 是每项紧凑 JSON 的字节数；`turns` 是节点数）。超出预算时整段删除最旧的段，规则与 `budget::plan_compaction` 第 4 步相同的部分是：最旧的段先删、整段删、含 `system` / `developer` 项的段不删、没有 `call_id` 的工具项不移除、调用与结果不在同一个被删段里就整对保留、删到预算内就停。被裁剪的前缀是一个新的自包含根，只含保留下来的项，后续提交挂在它下面。裁剪后仍超出预算时整条拒绝，回执是 `Capacity`。

门禁只管前缀：本轮后缀、工具目录与输出预留不计入。**未设 `rewind_gate` 时锚点前缀不做裁剪，整体预算由宿主的上下文预算负责。** 尾段保护（`keep_recent_items`）与图片保护（`spares_images`）不在本任务范围：归档里的项没有 pin / deletable 标记，这里也不按图片保护跳过含图片的段。

**`set context.anchor`**：节点锚点按 drain 处理——在途轮次保留发射时的配方，替换被停放，期间不发射新轮次；最后一轮结束后新前缀生效（`Kernel::set_pending_anchor` 把前缀记在配方上，`rebind` 在配置生效时取用；配置里记的锚点文本与停放的前缀不一致时丢弃）。注册表里 `context.anchor` 的变更类别仍是 `hot`，drain 语义由 `Harness` 强制。

宿主混用 `tg set` 和 `Kernel::replace_config` 时，取消停放的配置、切换到其他锚点或改为非模型目标，会同时丢弃待生效的节点前缀。以后直接写回相同的锚点名称不会恢复这段前缀。保留同一前缀的优先级等热编辑仍等旧轮结束。若还要修改这段前缀的 `context.rewind_gate`，请通过 `Harness` 的 `tg set` 重新检查归档权限并按新预算裁剪。直接替换配置无法重算前缀，此时返回 `ReplaceError::Budget`，原有停放版本和前缀保持不变。

当 `context.rewind_after` 将下一轮的前缀回退到本周期的归档锚点时，宿主保留该前缀的来源，发送请求前重新检查读取权限。若随后应用的 `context.edit` 成功，新节点成为来源。若编辑被拒绝，回退后的前缀和来源保持不变。回退不会改写已提交的历史。

持久检查点用可选的 `recipe.rewind_depth` 记录当前回绕周期已经完成的提交次数。恢复时，宿主沿已保存前缀的父链找回周期起点，不沿编辑审计链接返回旧分支。深度只允许 1 到 99，并且不能超过实际父链长度。周期结束或编辑换掉当前前缀后，检查点省略该字段。旧快照缺少该字段时，从已保存的前缀开始新周期。旧读取器会拒绝包含该字段的文件，回退时需使用升级前配套保存的检查点和归档。

运行 `cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test trigger_wiring -- rewind_after_restart_` 可复验连续重启、模型编辑、配置编辑及旧快照。

**诊断事件**（`Harness::drain_anchor_events`，不在契约事件队列里）：`Bound { trigger, anchor, node, prefix, trimmed }` 与 `Refused { trigger, anchor, reason }`。`new` / `copy` / `reincarnate` 的回执形状不变（仍是 id 字符串），裁剪了多少、哪一段、为什么在 `Bound` 事件的 `trimmed` 里。继承来的节点派生前缀不重绑，不发 `Bound`；授权失败发 `Refused { reason: Denied }`。

### 2.2 Ring 暴露

- Ring 2：只有 `+` / `Tn+`，其余一律 `Ring` 错误。
- Ring 1：`+`、`list`、`get`、`set`、`pause`、`resume`、`renew`、`stop`；`Kernel::enable_management(h, true)` 之后该 Trigger 的后续轮次拿到完整语法。正式 `hr-host` 入口由宿主配置的 `triggers[].management: true` 调用这一开关；只对 supervisor 的 Functions 模型 Trigger 有效，缺省关闭，仍按实际授权逐条检查。
- Ring 0：完整。
- 旧槽位的 Ring 1 在未 `enable_management` 时只放行 `+`（`tests/harness.rs` 的既有断言）。执行层（`manage::apply`）再检查一次。

### 2.3 权限

- `Harness::allow / withdraw` 建立与收回**宿主根授权**，幂等。名字可以是契约对象（`read`、`write:source.period_ms`、`reincarnate`…）、注册表别名（`text`、`ms`、`effort`…）或旧名（`get`→`read`，`pause`→`pause`+`resume`）。`@` / `@@` 前缀表示 `manage` / `manage_manage`。
- 旧槽位的持有者还要有对应的内核权限位（`text`→MESSAGE、`ms`→FREQUENCY、`effort`→INFERENCE、`delete`→REVOKE）；契约实例的权限位由配置决定，不走这张表。
- 宿主 API 同样遵守 Ring 方向：低 Ring 拿不到高 Ring 目标上的授权。
- 三个级别互相独立：`manage_manage` 不能当 `manage` 用；撤掉中间一级会级联撤掉它下面发出的一切；Trigger 不能给自己授权；宿主根授权 Trigger 撤不掉。
- `Harness::set_ceiling(who, target, right, level)` 给某个持有者设上限，只约束 Trigger 发出的授权。
- `macro`、`policy` 两个名字属于旧浏览器宿主，契约里没有对象，由 `Harness` 自己的小表按旧规则处理。
- 被停掉发射的实例仍可寻址，仍可作为授权目标。

### 2.3.1 模型侧能力撤权

`revoke <Tn> <caps>`（两个参数）撤销某个实例的**内核能力位**，其余位、配置与授权都保留。`<caps>` 是逗号分隔的能力名，集合是 `contract::perm::Verb` 的运行能力动词加 `renew`：`hid`、`tts`、`hud`、`virtual`、`view`、`run`、`signal`、`commit`、`renew`、`revoke`、`delegate_frame`。三参数的 `revoke <who> <Tn> <right> [@|@@]` 语义不变，只动权限存储。

- 权限：调用者对 `Tn` 在每个被撤的能力动词上都要有 Use 级授权，缺一项整条以 `permission` 拒绝，不部分执行；之后还要通过 Ring 方向检查，并且调用者自己持有内核 REVOKE 位（`Kernel::revoke` 对调用者的门槛），否则同样整条拒绝。权限判定先于一切，不看目标是否存在。REVOKE 位有两个来源：宿主注册实例时授予；或由持有该位的创建者经 `new` / `copy` / `reincarnate` 继承——只继承这一位，且只对模型目标（入口必须覆盖实例的每一位）。
- 效果：`Effect::Revoke { target, bits }`，由 `Harness` 调 `Kernel::revoke(Some(caller_turn), target, bits)` 执行，只撤目标当前持有的位；在途轮次与之后的调用在下发点按新权限复查。不动权限存储，宿主根撤不掉。提交点不返回错误：每条撤销与停发射在第一段先过内核的只读门槛（`can_revoke` / `can_stop_firing`），第二段只落地。
- 例外：内核会在 RUN 位消失时终止**非模型**实例，所以 `<caps>` 含 `run` 且目标在内核里就是这样的实例时，这条命令等价于 `stop <Tn> all`——需要 `stop` 的授权与 Ring 方向，缺则整条 `permission` 拒绝、世界不变；通过时按 `stop all` 执行（清理权限存储、回执 `scope: "all"`、事件 `Stopped`）。是否这样的实例**以内核槽位的实际状态为准**（槽位带 cancellation）；契约配置里的 `target.kind` 在替换被停放期间可能已经换成新值，不作为依据。内核里仍是模型实例时 `run` 只清 RUN 位，实例继续运行。
- 边界：`stop <Tn> fire`、`stop <Tn> all`、`delete` 不变；`revoke <Tn> fire` 不接受（用 `stop`）；`all` 不是能力名；未知名、重复名、空名都返回 `invalid`。`capture` 与 `inference` 有内核位但契约里没有对应动词，没有任何授权能命名它们，所以这条命令不接受这两个名字。
- 回执：`{"ok": true, "id": "T2", "revoked": ["hid", "tts"]}`，`revoked` 只列实际撤掉的位；一位都没持有时 `revoked` 为空、`note` 说明未持有。`get <Tn>` 的输出带 `capabilities`（该实例还剩的能力位）；`perms <Tn>` 在调用者对该目标持有至少一条授权时同样带 `capabilities`。
- 事件：一条 `ConfigEvent`，类型 `Revoked`，`note` 是实际撤掉的能力名；一位都没撤时不发事件，实例状态不变，继续运行。`Revoked` 有三种含义，靠 `note` 区分：`fire` 是 `stop fire`，能力名列表是能力撤权，`None` 是内核自己的终态事件（实例已被终止）。
- 同一代内单调，没有恢复路径；`reincarnate` 产生的新代际按默认位重新开始，是唯一的恢复方式。

### 2.4 锚点与生命周期

- `new base`：用**本轮发射时**的前缀快照。`new self`：预留并暂存（`awaiting`），本轮 `commit_branch` 之后才激活；断流或未提交（`fail`）则清理，权限与配置一并删除。`new Tn`：用 Tn 当前的前缀。
- `new self` 和 `sleep` 的子实例等待父轮提交时，已获授权的 `reincarnate` 返回 `Capacity`，原实例继续等待。父轮提交并激活子实例后可重试。父轮失败时预留照常回收。
- `new C<id>` / `new node:<id>`：用该节点之前的上下文；`copy` / `reincarnate` 的配置写着节点锚点时同样如此。解析、授权与预算见 §2.1.1。
- `copy`：复制配置，不复制授权、在途状态、已消耗次数；创建者只得到它在源上持有的 `use` 权的镜像。
- `new` 可以指定程序目标；旧锚点的子实例固定为周期模型实例。
- `stop Tn fire`：**只停发射**。该代不再有任何新轮次，挂起的 Grace 一并取消；在途轮次按原有权限自然收尾（工具调用、程序效果、上下文提交都允许）；实例保持可寻址，`get` / `perms` / `list` 里状态为 `stopped`；同一代内不能恢复发射（`resume`、`set`、宿主替换都不行），要再发射用 `reincarnate` 或新建；槽位占用到 `delete`、到期或 `stop all`；宿主已挂起的替换在在途轮次排空后照常生效。内核入口是 `Kernel::stop_firing`。
- `stop Tn all`：撤销全部权限；在途效果在提交点被拦；程序被取消（撤 RUN：共享实例协作取消、独占实例强停）；随后实例退役。
- `delete Tn`：同 `all`，并从权限存储与执行者的路由里移除。
- `reincarnate Tn {json}`：同槽位产生下一代 `T<n>.<g+1>`，不得把 Ring 升到调用者之上，需要 `reincarnate` 权。旧代的轮次可以在途（发出命令的那一轮），返回时按 stale 结束；别的在途轮次会拒绝。什么都不继承，宿主需要重新给新代授权。
- 续订需要内核 RENEW 位与 `renew` 授权两者。

对宿主已接管的模型流，`stop Tn all` 和 `delete Tn` 会让 `Host::next_wake_us` 安排下一步。宿主请求取消该代的模型流、撤回未开始的设备动作，并按轮次释放持有的输入，无须等待模型结束。已开始的设备动作仍按真实回执结算，随后该轮报告 `round.aborted`。其他代和其他任务不受影响。单独撤销模型的 RUN 权限或执行 `stop Tn fire` 都不触发这条取消路径。在 `kernel` 目录运行 `cargo test --offline --locked --test trigger_wiring -- unloading_a_` 可复验确认轮、独立流和迟到回执。

### 2.5 回执形状

`new` / `copy` / `reincarnate` 返回 id 字符串；`list` 返回数组；`get` 返回对象（另带旧字段 `text`、`ms`、`effort`、`paused`、`remaining`、`expires_us`、`rights`、`capabilities`，以及 `anchor` 与 `anchor_pending`：生效配置里记的锚点文本、等在途轮次排空的锚点文本，调用者读不到 `context.anchor` 时不出现；`anchor` 是配置文本，不说明绑定的前缀来自哪里）；`perms` 返回对象；`revoke <Tn> <caps>` 返回对象（`id` 与 `revoked`）；其余返回 `true`。错误映射：`Budget`→`Capacity`，`Ring` / `Permission` / `NotFound`→`Denied`，其余→`Invalid`；超长行→`TooLong`。节点锚点按同一张表：裁不到预算内是 `Capacity`，其余拒绝是 `Denied`（不泄露节点是否存在），写法不合法是 `Invalid`。

### 2.6 事件

`Harness::drain_events()` 返回自上次调用以来的全部事件，两类混在一个 `Vec` 里：

| 操作 | 事件 |
|---|---|
| `new` / `copy` / `set` / `extend` / `pause` / `resume` / `stop` / `delete` / `reincarnate` | `HarnessEvent::Config`（同时在内核事件队列里） |
| `grant` / `revoke`，以及收编时补发的基础自权 | `HarnessEvent::GrantChanged { holder, target, right, level, granted, by, at_us }` |
| `revoke <Tn> <caps>` | `HarnessEvent::Config`，类型 `Revoked`，`note` 为能力名列表 |
| `renew`（`+`、`Tn+`、`renew Tn`） | `HarnessEvent::Renewed { trigger }` |
| `list` / `get` / `perms` | 无 |

锚点解析另有一路诊断事件 `Harness::drain_anchor_events()`（`Bound` / `Refused`，见 §2.1.1），它不在上表里，也不在 `Kernel::drain_events()` 里：被拒的命令仍然不留任何契约事件。

`ConfigEvent` 仍可从 `Kernel::drain_events()` 取到。

## 3. 旧写法兼容

| 旧写法 | 契约写法 |
|---|---|
| `grant who Tn @text` / `@@text` | `grant who Tn text @` / `@@` |
| `get` | `read` |
| `{"ms":N}` | `{"source":{"period_ms":N}}`（创建时带 `kind`、`first_ms:null`） |
| `{"text":"…"}` | `{"input":{"blocks":[{"text":"…"}]}}` |
| `{"effort":"…"}` | `{"inference":{"effort":"…"}}` |

旧锚点上的 `new` / `copy` 额外补齐：周期源、文本块、`rpm_class=reserved`，以及创建者在子实例上的 `get/text/ms/effort/pause/delete`。

## 4. 动作集

`Action` 共 20 个内置动作，原有 11 个行为不变（`click`、`hold_key`、`hold_button`、`move`、`focus`、`virtual_click`、`type`、`speak`、`display`、`announce`、`capture`），新增 9 个：

| 动作 | JSON | 占用 |
|---|---|---|
| `DblClick{x,y}` | `{"action":{"dbl_click":{"x":1,"y":2}}}` | Click |
| `Press{code}` | `{"action":{"press":{"code":65}}}` | Key(code) |
| `KeyUp{code}` | `{"action":{"key_up":{"code":65}}}` | Key(code) |
| `ButtonUp{button}` | `{"action":{"button_up":{"button":"left"}}}` | Button |
| `Drag{from_x,from_y,to_x,to_y}` | `{"action":{"drag":{…}}}` | Drag（指针 + 左键 + Click） |
| `Scroll{dx,dy}` | `{"action":{"scroll":{"dx":0,"dy":120}}}` | Pointer |
| `Hover{x,y}` | `{"action":{"hover":{"x":5,"y":6}}}` | Pointer |
| `FillAt{x,y,text}` | `{"action":{"fill_at":{"x":1,"y":2,"text":"hi"}}}` | Typing（与 `Type` 相同） |
| `ScrollAt{x,y,dx,dy}` | `{"action":{"scroll_at":{"x":1,"y":2,"dx":0,"dy":120}}}` | Pointer（与 `Scroll` 相同） |

指针类另有按对象编号的形式：`click_object`、`dbl_click_object`、`fill_object`、`hover_object`、`scroll_object`、`drag_object`。对象编号由设备桥在取得资源之后解析，内核不解析、不缓存位置；资源声明与坐标形式一致。键与按钮的按下和释放占用同一控制；`Inputs::begin` 处理单控制动作（`ScrollAt` 与 `Scroll` 一样不移动指针，`FillAt` 与 `Type` 一样不占控制），`Inputs::begin_drag` 处理拖动（要求指针仍在起点）。所有动作 `deny_unknown_fields`。同名方法也是 Kernel Program 入口（`fill_at`、`scroll_at`）。

## 4.1 流上取回与归还 Turn

`Kernel::open_stream` 消耗 Turn，流打开期间需要 Turn 的意图（tg、回复、信号、调用、程序）拿不到 Turn。宿主可以用两个入口把它取出来：

- `Kernel::take_stream_turn(s) -> Result<Turn, Error>`：把该流轮次里的 Turn 交给宿主。已被取走、已关闭、或由内核自己持有的本地轮次（程序效果、`local_signal`）拒绝。
- `Kernel::restore_stream_turn(s, turn) -> Result<(), (Turn, Error)>`：归还。序列与来源必须与取走时一致，否则返回 `Error::Mismatch` 并把 Turn 原样退回；宿主在持有期间对 Turn 做的事（续订标记、暂存标记）随它一起回来。
- 取走的 Turn 只能经 `restore_stream_turn` 归还：`open_stream` 拒绝它并原样退回；`fail` / `finish` 遇到它什么都不做（不释放 `active`、准入与任何状态）；需要拿回 Turn 的宿主用 `Kernel::try_fail` / `Kernel::try_finish`，被拒时 Turn 原样退回。
- `Turn::twin()` 是同一轮次的第二个句柄：序列、来源、Ring、目标、令牌与快照相同，标记是调用那一刻的副本，不带信号负载。宿主担心弄丢取走的 Turn 时，可以留一个 twin，用它归还。twin 不携带信号负载、回复通道与资源引用：用 twin 归还的轮次之后读不到 `signal_payload()` / `arguments()` / `sender()`，`reply` 也不通；需要负载的宿主保留原 Turn。
- 轮次**在途**时，被取走的 Turn、它的 twin、任何同序列的句柄，`open_stream` 一律拒绝并原样退回。轮次结束后，同序列的句柄可以再开一轮，它的完成不释放任何东西（`Stale`）。内核按（来源，序列）记录在途轮次；同一轮次完成两次时第二次什么都不做，不会重复释放 `active` 或准入。

取走期间：

| 入口 | 行为 |
|---|---|
| 已下发、等待回执的作业（`valid_job`、`valid_job_at`、`job_done`） | 照常有效、照常推进 |
| 别的流的 `next_job` | 照常 |
| 本轮等待中的调用 | 不再下发；本轮有等待调用且没有别的作业可发时 `next_job` 返回 `Error::TurnTaken` |
| `tool_chunk`、`symbol_delta`、`compact_delta` | `Error::TurnTaken`，被拒的内容不入队 |
| `close_stream`、`abort_stream`、`collect_stream`、`collect_local`、`collect_result` | `Error::TurnTaken` |
| `status`、`receipts`、`first_action_us`、`set_priority`、`first_token`、`bind_roi` | 照常 |

管理命令在流上执行后，同一流里后到的效果在下发时按**新权限**复查（调度器不缓存授权结果）。

## 4.2 准入计数

`Kernel::admission_charges() -> (u64, u64)` 返回累计记账次数和累计拒绝模型轮的次数。`Kernel::admission_inflight() -> usize` 返回当前占用的模型并发槽数。宏内模型请求的租约单独记账，沿用调用轮的并发槽。程序轮不记账。未配置准入时，两项查询分别返回 `(0, 0)` 和 `0`。

## 4.3 调用者身份

`Turn::caller() -> Option<Handle>`：由 `call` 或 `signal` 唤醒的轮次读到的调用者，是内核在投递时记下的发送者；定时、条件、外部来源启动的轮次为 `None`。身份不从负载里取，负载里叫什么都不影响它；调用者不因这次调用得到目标上的任何权限，被调用者产生的效果按它自己的权限下发。`call` 的轮次另有 `sender()`（回复通道的收件人）与 `arguments()`；`signal` 的轮次没有负载。

## 5. 配方绑定

`Host` 中以程序为目标注册的 Trigger，可以通过已授权的 `tg set` 或宿主的 `replace_config` 切换到模型。首次切换生效后，若尚无配方且 `context.anchor` 为 `base`，宿主在下一次调度前按当前配置和权限绑定空前缀。停放的修改需等旧轮结束。切换不会授予归档编辑权。已有配方的 Trigger 经过程序轮再切回模型时保留原历史。

未解析的锚点不会退回空前缀。若首次绑定失败，同一代 Trigger 在后续编辑生效时可以重试，例如将锚点明确改回 `base`。重试资格仅在当前宿主内存中保留，不写入检查点。重启后需核对恢复的配方，单独使用 `Kernel` 的应用仍需自行提供前缀。可运行 `cargo test --offline --locked --manifest-path kernel/Cargo.toml --test trigger_wiring first_model_after_program` 复验。

`Kernel::bind_config_prompt(h, prefix)` 只接收宿主给的不可变前缀，后缀全部来自配置；注册与每次配置替换（hot 立即、drain 排空后）都会 `rebind`。`Kernel::check_config_binding(config, prefix)` 回答“能不能绑、为什么”，创建实例之前先问它：

| 配置 | 内核 |
|---|---|
| `input.blocks[i]`：`text` | `Block::Text` |
| `image` / `video` | `Block::Feed{id:i, Frames, preroll_ms}` |
| `audio` | `Block::Feed{id:i, Audio}` |
| `program` / `receipts` / `sql` | `Block::Feed{id:i, Text}` |
| `timing` | `Block::Timing` |
| `tools`（`params.names`） | `Block::Tools(offers)`，取自 `Kernel::define_tool` |
| `capture.feeds[j]` | `Block::Feed{id: feed.id \| 2^31, Frames, window.preroll_ms}` |
| `input.tools.core` / `tail` | 是否携带核心工具 / 尾部 `Offer` |
| `inference` | `Profile{effort, protocol, target_ms}` |
| `validity.max_age_ms` / `skip_after_newer_success` | `Freshness` |
| `validity.guards` | `guard_bindings(h)`（`entry` 或 `*`） |

块 Feed 的 id 是块在配置里的位置；采集 Feed 的 id 加上 `prompt::CAPTURE_FEED_ID_OFFSET`（2^31），两者不会撞号。配置里采集 Feed 的 id 自己带了这一位时绑定被拒（`BindError::FeedId`），**注册与替换配置时同样被拒**（`RegisterError::Binding(BindError::FeedId)`、`ReplaceError::FeedId`），注册、热替换与排空替换都过检查。被禁用的块不绑定。在途轮次保留发射时的配方快照。`validity.guards` 只绑定入口，回调是宿主代码；正式宿主从 `guard_bindings(h)` 生成声明式回调并用 `Kernel::install_declared_guards` 安装完整声明列表，内核在 `dispatch_next` 中检查安装是否缺失、过期或权限快照已变，拒绝原因由 `Kernel::guard_refusal` 给出。旧 `Kernel::set_guard` 仅手工整方法回调，不覆盖声明入口。程序守卫入口使用 `Body::Guard(GuardFn)`，返回 `GuardVerdict::{Allow, Deny, TimedOut}`，只读最终动作且不能提交；引用仅接受规范 `P<十进制修订号>.<函数>`。`program_any_click(_dynamic)` 与 `program_track_click` 在动作轮上记录经认证的调用者 Handle 作为 `guard_authority`；`dispatch_next` 在资源取得、最终 `Action` 解析之后同时检查 job source 与调用者的有效守卫（两方声明取 AND，多 callback 先 staged approval 再真实 submit），调用者撤权/退代/声明陈旧以 `ConditionFailed` 拒绝。

## 6. 契约槽位贯通

- `programs`：`enqueue_program` / `next_program` 认契约槽位；`target.policy`（`parallel` / `ordered` / `latest` / `exclusive`）决定同实例轮次是否串行；未知程序、模型轮次、无配置槽位返回 `Err(item)` / `None`，不 panic。
- `signals`：`signal_named` 按配置里的名字投递。**按句柄寻址的 `signal` 与 `call` 只到达名字为空或 `*` 的 signal 端点**（与旧行为一致）；外部来源槽位不是信号端点。
- 仅供调用的端点：`source.call_only`（可选布尔，默认 `false`，缺省与 `null` 等同 `false`）为真时，该 signal 端点只接受按句柄寻址的 `call` 与 `signal`。具名投递（`signal_named` / `deliver` / `deliver_checked` 的按名字路径）在匹配阶段就跳过它——不记 fire、不占配额、不产生轮次、不发事件、实例状态不变。`*` + `call_only` = 只接受按句柄的调用（`*` 仍让具名广播匹配到它，但被跳过）。只在 `source.kind = signal` 时可为真，其它来源在配置校验时报 `source.call_only.only_signal`；为真时 `source.signal.name` 必须是 `*`（按句柄的调用只到达名字为 `*` 或空的端点），否则在配置校验时报 `source.call_only.only_star`。
- 信号负载：`signal_with` / `signal_named_with` / `deliver_with` 是在 `signal` / `signal_named` / `deliver` 上加可选负载的入口；旧入口签名不变，不带负载时行为与从前一致，`null` 与 `None` 视为无负载。带负载的轮次像 `call` 一样装上 `Message { from: 发送者, args: 负载 }`：`Turn::signal_payload()`（同 `arguments()`）读负载，`Turn::sender()` 读发送者，`Turn::caller()` 读内核记录的调用者。宿主广播（`deliver_with`）没有发送者，`sender()` 与 `caller()` 为 `None`。发送者只由内核写入；负载是不透明 JSON，不参与任何权限判定。信号没有回复通道，`reply` 对它返回 `false`。`arguments()` 的下游随之变化：带负载的信号轮次经 `invoke_kernel` 调用内核程序入口时，入口参数就是负载（不带负载时是 `null`）；`Deployer::next` 的默认请求行是负载的 JSON（不带负载时是事件编号）。
- 限额：负载按契约的输入上限检查——序列化后至多 256 KiB（`MAX_PATCH_BYTES`）、单个字符串至多 64 KiB（`MAX_TEXT`）、嵌套至多 16 层（`MAX_JSON_DEPTH`）。超限的信号返回 `tools::Error::Limit`，不产生任何轮次。
- 信号负载进输入块：块的 `source` 可以写 `signal`（`program` / `sql` / `receipts` 三种产出文本的块类型），表示“当前轮次的信号负载”。内核把它绑成配方里的一个文本 Feed（id 带 `prompt::SIGNAL_FEED_ID_OFFSET`，介于块位置与采集 Feed 之间），组装提示时由内核自己取值：负载是字符串就用原样文本，是其它 JSON 就序列化成紧凑文本，没有负载就是空文本（不产生内容），宿主不需要解析它。只允许 `source.kind` 为 `signal` 或 `external` 的 Trigger 使用，其它来源在配置校验时报 `input.blocks.source.signal_source`；`image` / `video` / `audio` 块不接受它。块在配方里的顺序按配置顺序；注册与替换后的重绑与其它块一致，在途轮次保留旧配方。
- `executor`：`register_executor` 的路由与 `run_macro` 的目标可以是契约 signal 槽位（名字为空或 `*`）；到期时间仍取执行者自己。
- `managed`：`bound_triggers` / `retarget_allowed` / `retarget_program` 走 `Kernel::config`；热切换先检查全部槽位，再一次性提交，在途轮次返回后才生效。

## 7. 续订模式与宏目标

- `renew_mode = explicit`（默认）：正常轮次没有续订就进 Grace，再静默则停止。
- `renew_mode = auto`：正常完成后保持运行，不补 Grace。
- 热更新在 `explicit` 和 `auto` 之间切换时，普通轮的静默按发射时的配置解释。后续轮次使用新配置。旧轮迟于新轮结束时仍按决策序号去重，当前撤权、次数上限和停止状态仍优先。
- 变化帧轮静默结束时不补 Grace。即使同一拍排空并切换了来源，也要等新来源自己的事件。切换到 `frame_change` 时，监听器必须等待实际变化或锚点。新来源生效时清除旧来源尚未发射的确认。排空期间撤回这次切换，原来源保留确认。
- `renew_mode = once`：发射一轮后结束，不产生终态。它的准入负载按 `limits.max_fires` 计算。
- 实例已有发射记录时，改为 `once` 会取消未启动的确认轮。调低 `max_fires` 至已用次数或更低时，实例以 `exhausted` 结束。没有在途轮次就立即释放槽位，否则等最后一轮归还许可。`stop fire` 仍保留实例。
- `tg pause` 保留未发出的确认轮，`tg get` 显示 `paused`。恢复后仍可发出一次免费确认。等待替换配置生效期间，未发出的确认轮显示 `draining`。
- `lifecycle.grace`：常驻确认模式。该实例由来源事件启动的每一轮都是确认轮（`Turn::is_grace()` 为真，仍需显式续订），但照普通轮计一次 fire，并照常推进周期、冷却、`owed` 与 `once` 的 spent、记录 `last_fire_us`；达到 `max_fires` 即 `Exhausted`，续订不能延长预算。只有静默后紧邻的一次 `Event::Grace` 确认免 fire（`renew` 仍不增加 fires/expiry）。
- 宏目标：`TargetKind::Macro` 现在映射为 `Target::Macro { id: u64, version: Option<u64> }`；注册表与宿主在独立模块，内核不检查宏是否发布。`target_of` 与 `check_target` 返回/接收该变体；`check_target` 要求配置的权限含 `Rights::RUN`（错误 `TargetError::Rights`），缺 `target.macro` 或 id=0 报契约校验/`TargetError::NoMacro`。`TargetError::MacroUnsupported` 已移除。内核只把直接宏钉进 `Turn`；宿主派发该轮时由同一个 `MacroRunner` 解析 published/未退役版本、live `use` grant、批准、预算与步骤权限，启动前拒绝不在内核生成效果。
- 直接宏的 `target.macro.id` 是 `u64`，宿主按规范十进制字符串映射到注册表 `MacroDef.id`（见 `docs/MACROS.md` 第 12 节）；`version` 为 null 取启动时最新未退役版本，显式版本固定，均不回退。
- `Kernel::macro_effect` 的 owner 接受 `Target::Llm` 与 `Target::Macro`：模型 `macro` 意图与直接宏目标共用本地效果 lane，program/kernel 轮次仍被拒绝。`Target::Macro` 的 `program_id()` 为 `None`、不属于具名调用入口。
- 旧 `contract::compat` 的 `LegacyTarget::Macro` 映射到契约 `MacroRef { id, version }`，旧入口也可表达直接目标。

## 8. 已知限制

- 直接宏目标的标识映射与版本/授权动态解析在宿主边界完成：内核无法独立验证 published 状态或 grant；没有宿主时只注册/发射 `Turn`，不会执行任何宏效果。
- 契约槽位与旧槽位的 `bind_exclusive` 走同一条 `bound_to` 路径：同一独占 Trigger 的后续调用返回 `AlreadyExists`（不是 `PermissionDenied`），由首次绑定安装的私有 Job stop handle 在撤 RUN 时终止；共享/不同 Trigger、旧句柄或已撤 RUN 仍拒绝。正式进程的多轮独占与撤权 OS 退出由 `host_process::a_periodic_exclusive_managed_instance_completes_repeated_rounds_and_revocation_still_terminates_its_os_job` 覆盖，`managed_lifecycle::a_periodic_trigger_completes_repeated_exclusive_calls_on_the_same_dedicated_binding` 直接验证重复绑定。
- 归约器内部的 Ring 方向检查无法经 `Harness::tg` 自然触发：宿主 API 本身就不发跨 Ring 的授权；测试用 `Harness::inject_fault` 强制。
- `Harness::inject_fault` 是生产代码里的测试钩子（`#[doc(hidden)]`）：需要它的测试是集成测试，链接的是普通库，`#[cfg(test)]` 项在那里不存在。它只在设置了故障时生效，且只有 `new` / `copy` / `reincarnate` 的步骤会看它；`Commit` 只拦创建类命令。
- 声明式 guards 由宿主 `Host::sync_guards` → `Kernel::install_declared_guards` 安装；`set_guard` 保留为无声明入口的手工回调，不能覆盖声明。托管进程入口不适用于同步守卫，`Body::Guard` 只接受本地可信 Rust 闭包。`target_visible` 对象证据按 scene epoch、对象自身 generation、候选快照年龄（默认/上限 2 秒，可由更小 `device.scene_max_age_us` 收紧）分轴核验。
- `stop fire` 之后 `Kernel::state` 报 `Revoked`（契约状态里没有 `stopped`），`permits` 不再含 FIRE；`Harness` 的回执把它改写成 `stopped`。
- `stop fire` 之后 `Harness::deadline` 只报到期时间而不是空：到期是唯一还能发生的事，返回空会让这个槽位永远占着。
- `Harness::tg` 每次都克隆整张配置表并给权限存储做快照，实例多时是 O(n)。
- 契约侧唯一的改动：`contract/perm.rs` 增加了 `PermSnapshot`、`PermStore::snapshot` 与 `PermStore::restore`（只增不改），往返测试在 `kernel/tests/contract_perm.rs`。
- `macros/def.rs` 的动作表补了 `fill_at` / `scroll_at` 两项（HID）：新增 Builtin 使 T-MAC1 的动作表一致性测试失败，必须同步。
- 能力撤权只撤不授：没有给模型“授予能力位”的命令；`reincarnate` 产生的新代际按默认位重新开始。
- 契约创建的程序目标实例不继承 REVOKE 位（入口必须覆盖实例的每一位），不能用这条命令当调用者。
- 未关闭的流与未归还的 Turn 一样占住实例的 `active` 与准入槽位；内核按（来源，序列）记在途轮次，只防同轮次重复完成，不回收被宿主丢掉的轮次。
- `docs/CONTRACT.md` 是 `contract::docgen` 的生成物，命令表新增 `revoke <Tn> <caps>` 后用 `HR_CONTRACT_DOC_WRITE=1` 重新生成；`contract_doc_is_current` 强制它与注册表一致。
- 信号负载块只在 `signal` / `external` 来源的 Trigger 上可用，且只对产出文本的块类型（`program` / `sql` / `receipts`）有效；块本身不解析负载的形状，旧宿主信号端口的文本（`{"text": …}`）由宿主用 `signal_with` 原样传进来。
- 节点锚点的前缀预算只认 `context.rewind_gate`；没设门禁时不按模型上下文窗口裁剪。裁剪以整段为单位，不做项级压缩（`budget::plan_compaction` 的前三步没有用到），也没有尾段保护与图片保护。
- 节点派生前缀的来源按 §2.1.1 的顺序判定：配方记的节点、配置文本、前缀在归档里的谱系。宿主用 `retarget_prompt` 换到一条归档里没有、也没有用 `retarget_prompt_from` 说明来源的前缀后，它不再算节点派生，`new Tn` / `copy Tn` / `reincarnate Tn` 对它不做归档授权检查。宿主自己绑的前缀（`bind_config_prompt` / `bind_prompt`）同样不算，除非它恰好是归档里的节点链。
- 被裁剪的前缀保存成新根后，它的谱系就是那个新根：继承它要能读新根（宿主需要授权），与裁剪前的授权无关。
- 被裁剪的前缀作为新的自包含根首次保存时继承来源结构链与 `edited_from` 来源链的 `content_classes` 并集及最大 `clearance`（Harness 在 CachePoint 上携带 provenance，`save_batch` 对 `parent=None`/未保存祖先前也应用，并传给后续子提交）；`creator` 仍为 NULL。宿主若显式重标需自行调用 `label`/`label_content`。
- `Harness` 挂上归档后，归档在 `Mutex` 里，`Harness::archive()` 返回守卫；持有守卫期间不要再调用 `Harness` 的其他入口。

## 9. 测试入口

在仓库根目录运行 `cargo run --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --features sqlite --example compare_context_policies -- --repeat`，可对照追加、整段摘要和局部编辑。默认四轮，`--repeat` 增加第二次更正后的第五轮。示例从编辑回执重读归档节点，再核对下一次实际请求。两次的输入大小分别见 `input_json_bytes` 和 `repeated_input_json_bytes`。这两个数字只计入序列化后的输入，脚本没有供应商的缓存用量回执。

同一示例的测试还尝试只移除上一次编辑调用，留下它的回执。宿主必须拒绝这次编辑，下一次请求应保留先前提交的完整历史。运行 `cargo test --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --features sqlite --example compare_context_policies` 可复核。

`kernel/tests/harness_contract.rs`（tg 全命令、暴露顺序、三级权限、锚点、可读字段、事件、版本、两种 stop、失败注入矩阵、配方绑定、权限先于预检、命令锚点决定前缀）、`capability_revoke.rs`（模型侧能力撤权）、`signal_payload.rs`（信号负载与发送者）、`signal_input.rs`（信号负载作为输入块来源）、`actions_extended.rs` 与 `actions_targeted.rs`（动作集）、`stream_turn.rs`（流上取回与归还）、`caller_identity.rs`（调用者身份）、`contract_slots.rs`（契约槽位、续订模式、替换遗留）、`kernel_contract.rs`（注册与替换）、`contract_perm.rs`（权限存储与快照往返）。

`kernel/tests/anchor_nodes.rs`（历史节点锚点：获准节点的前缀逐条比对与归档分支关系、编辑节点、未获准 / 不存在 / 跨 Ring / 清除级别 / 限字段 / 无归档的拒绝且世界不变、按累计量裁剪与报告、`set context.anchor` 的 drain 语义、带前导零的写法与超范围检查点号的拒绝、`copy` 以节点为锚点、节点派生前缀经 `new Tn` / `copy Tn` / `reincarnate Tn` 换手时每种来源都要获准、宿主重装前缀后来源不丢、`reincarnate` 以节点为锚点、程序目标的节点锚点、`base` / `self` / `Tn` 不变、宿主根及其预算、语法入口）。

## 10. P01/P02 模型时钟、`sleep` 与宿主提示

- `tg sleep <delay_ms> [json]` 是 `contract/tg.rs` 的 `Op::Sleep`/`TgCommand::Sleep`，只加入完整语法 `Exposure::grammar/schema_for`；Ring 2 与未开启 `management` 的 Ring 1 在解析早期就是 `ring` 错。归约在 `contract/manage.rs::sleep`：先查来源可发射（Running、lifecycle.enabled、模型目标）、`New`+`Commit`+`Stop` 权限，再以来源任务配置为模板（新身份、一次source、self锚、限额收紧、shared预算）构造并 `spawn(deferred=true)`，随后 `stop(Fire)` 来源。失败路径不改变配置/状态/权限；Submitting Harness fault `Commit` 也拦下睡眠命令。
- `Harness::prepare` 对 Sleep 走与 `new self` 相同的锚/前缀/政策/准入/空闲槽位检查（授权失败统一 Denied），`execute` 注册延迟子代时只在该 Slot 上记 `awaiting_commit_only=true`；`Kernel::commit_branch → resolve_children` 允许此 sleep 子代在父代因自身 sleep stop fire 而失去 FIRE 后仍凭 COMMIT 激活，但父代 COMMIT 被撤、断流/失败（point=None）、FIRE 被非 stop 途径撤走或父代未 stopped 时仍回收；`Slot::stop/register` 清标记。激活后子代 recipe point 绑定本轮新提交前缀，调度仍由既有 `once.at_ms` 调度器负责，不新增状态源。
- `host/notices.rs` 纯函数 `clock_notice/grace_text/aging_for/aging_text/round_notice/append_to_request` 是宿主策略（`NoticeConfig` 在 HostConfig 顶层 `notices`，默认 3/75/3000，不是契约 Trigger leaf；契约字段数不变）。`assembly.rs` 在预算估算前加临时 `SuffixPart::Notice` 并限制 `degrade_suffix` 不把它算作真实块，生成 suffix 前移除；`host/llm.rs` 在 take Turn 前读真实 Grace/状态并在 stream 前追加到 ModelRequest。提示不进入 `round.suffix`/commit_suffix/CachePoint/归档。

## 11. P05 / G-14 内容类别与内核/宿主边界

- Principal：`history::Principal` 新增 `allowed_classes: ContentClass`（默认 `NONE`；宿主 `ALL`）。`Harness::set_content_classes(handle, mask)` 与 `Host::set_content_classes`/`ArchiveHost::set_content_classes` 同步；`History::principal` 把 `Harness.classes` 并入。`ContentClass` 位 `SECURITY=1`、`PRIVACY=2`、`HEALTH=4`；节点位必须是调用者集合子集，且 clearance 同时达标（AND）。
- `Harness::bind`、锚点 `C<id>`/`node:<id>` 绑定和模型前缀都经 `History::may_read`/`Archive::load_for` 类别过滤；无权与不存在对非宿主不区分（统一 `Denied`/`NotAuthorized`）。`kernel/tests/content_classes.rs` 的正式 HostConfig 矩阵验证了真实 `ModelRequest` 行、SQL 工具、`tg new C<id>`、`tg get/set` 和撤类别后下一轮不发请求。
- 成功锚定/派生的模型子实例：Harness 对继承前缀的归档节点给只读节点授权，Host 对动态实例后续 authored/裁剪前缀节点补只读节点授权（不向动态实例授予继承分支 Edit，保持只读锚定语义）；子实例自身 clearance/classes 仍是默认 0/NONE，带标签节点继续拒绝，宿主须显式赋权。
- 模型 `tg get`/`set`/`new` 永远看不见或写入宿主字段 `clearance`/`content_classes`；它们在 HostConfig 计划阶段进入 `PlannedTrigger`（`triggers[].clearance`, `triggers[].content_classes`），不进入 TriggerConfig，因此不在可编辑版本/模型配置里。`new`/`copy`/`reincarnate` 得到的子句柄默认 clearance 0/classes NONE（失败关闭），宿主可显式 set 赋权。
- 续轮/锚定派生/预算 `rewind_gate` 裁剪新根/显式编辑/压缩保存的节点由 `History::publish`/`save_batch` 继承 parent 与 `edited_from` 工作来源链全部类别并集（clearance 取最大）；trimmed root 的 provenance 在首次保存时生效并传给同批及后续子提交，替换文本不能洗白。旧 `label` 只改 clearance/creator；类别只能宿主 `label_content` 显式重标并写审计。`project_context`/`ArchiveHost::project` 是已清理的宿主独立自包含投影（classes=0、clearance=0、parent=NULL、edited_from=source），原节点不变。
- PHASE48 item 级首片（仅宿主 API，不暴露 tg/config）：`Archive::label_item` 显式标记 leaf 视图的逻辑 item 类别并单调抬高节点 union；`project_visible` 仅保留 label 为 allowed 子集的项并生成新公共投影节点，未标注/行缺失 fail closed；编辑/字段编辑/压缩/续轮继承 item 标签，节点级 union 与模型请求门禁不变。详见 `docs/CONTEXT-ACL.md` PHASE48 节与 `docs/ARCHIVE-HOST.md` §15.4。
- PHASE49 durable：item_content_labels/item_content_label_audit/item_labeled 保留在同一 durable archive SQLite；单一持久 item_label_revision 在每次证据相关写事务（label_item/label_content/publish/save_batch）严格+1（迁移初始0，读/恢复不加），checkpoint JSON仅保存 ArchiveRef.item_labels 证据（revision/counts/SHA-256 digest，不复制raw rows/audit），恢复拒绝旧revision回滚/同revision digest不一致，允许更新revision；旧checkpoint缺字段兼容，缺行+marker仍failclosed。详见 `docs/ARCHIVE-HOST.md` Checkpoint boundary 与 `kernel/tests/item_label_recovery.rs`。
- 未闭：节点内自动混合字符串脱敏/分类器、legacy browser 正式类别配置、自动摘要、新子实例凭证隐式继承。Host P08 checkpoint/recovery现以durable archive+evidence保留item标签（PHASE49）。详见 `docs/CONTEXT-ACL.md` PHASE48 节与 `docs/ARCHIVE-HOST.md` §15.4。


## Durable checkpoint snapshot/restore (P08)

`Kernel` exposes controlled checkpoint export/import through `kernel/src/checkpoint.rs` (and prompt recipe descriptors through `prompt.rs`). Contract-configured slots export identity/Handle generation, Ring/Rights, full validated TriggerConfig, version, used/limit counters, runtime timers, terminal status and recipe metadata. Restore revalidates every config through the contract validator, rejects capacity/slot/duplicate/unknown enum errors, restores kernel id/sequence, clears events and inflight sets, and marks every live restored instance paused; terminal/stopped/revoked states cannot be resumed. Legacy schedule-only slots and all in-flight turns/tokens are excluded. `Host::resume_recovered` is the only v1 resume API and does not rebase timers. See `docs/RECOVERY.md` for the full persisted model and open boundaries.

P05 host-only credentials are part of the durable snapshot since r8: `HarnessCheckpoint` carries both `clearance` and `classes` (optional pair), and `HostCheckpoint.archive_identities` carries ArchiveHost's optional principal overrides plus every handle's clearance/content-class mask. New snapshots validate the Harness and Archive sides against each other per handle before either is applied; both sides restore before archive-owned/lineage/stale-read decisions, so clearance-gated `reaches(read/edit)`, full-field `may_read`, `prefix_for`, SQL and delegated carry behave as before restart. A pre-P05 snapshot lacking both new fields is an explicit fail-closed migration to clearance 0/no classes (never a silent promotion from old clearance or current config); only one side missing, duplicate handles or invalid principal overrides are rejected. Dynamic host-set values and downgrades persist. `hr-host` static recovered adoption intersects the recovered snapshot with the current trusted plan and applies the result to both sides (verifying agreement), so config/identity mismatches never resurrect removed clearance or content classes. The archive ACL ledger also stores each attributed row's exact fingerprint (fields/issuer/at/derived_from/branch); reused SQLite grant ids and field-restricted successors cannot be mistaken for an old whole-branch Read or be revoked/carried through the successor. Pre-r8 snapshots with fingerprint-less active ACL entries are handled fail-closed: `stale_reads` always withdraws their legacy Harness source (never preserved by current DB reach); restore rejects branchless pre-r7 active entries before mutation, while branch-bearing legacy entries adopt only an unambiguous live whole-branch host row with `fields IS NULL`, saved branch root and no derived_from before reconciliation can revoke it. A reused-id restricted successor is not matched, not deleted and never becomes whole-branch carry authority; no legacy ledger entry is silently dropped leaving an unremovable old SQL Read. The same fail-closed rule covers fingerprint-Some mismatch/tamper (r10): restore withdraws a delegated Harness Read source unless the exact live row proves the complete fingerprint+branch; reconciliation may adopt/revoke a mismatched entry only from the exact saved grant id satisfying the host-issued unrestricted whole-branch predicate, so tampered at/fields/issuer/derived_from old whole rows are cleaned. Restricted/foreign successors are left untouched; an ambiguous mismatch pointing at another unrestricted whole-branch row is rejected before mutation.
