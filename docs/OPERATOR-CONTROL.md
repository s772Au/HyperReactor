# AnyMatching 本机 operator 控制面（W5-3）

`hr-host` 可以选择启用一个**显式、本机、仅回环**的 AnyMatching 处置端点。它补的是正式入口缺口：`Host` 已有 `authorize_any_task_operator` / `any_task_confirm` / `any_task_release` / `any_task_resolve_quarantine` 及统计查询，但此前 live 进程没有拿到该 capability 的命令行或本机通道。本模块不改变隔离判定、TTL、Click claim、并发上限、自动重放或恢复语义。

## 1. 默认完全关闭

- 不加任何 operator 选项时，`hr-host` **不创建 `OperatorRuntime`、不调用 `authorize_any_task_operator`、不绑定 operator socket、没有 operator 路由**；模型工具表也没有新增工具。原有面板 `/estop` 与该通道无关。
- 仅显式同时给出三个 live-run 选项才启用：

  ```text
  hr-host --config <host.json> --operator-port <N> --operator-token-file <path> --operator-actor <audit-name>
  ```

  - `--operator-port N`：在 IPv4 `127.0.0.1:N` 监听；`0` 让系统分配临时端口（本地 harness 用）。不接受非回环绑定地址。
  - `--operator-token-file PATH`：从本机普通文件读取高熵 token；文件最多 1024 bytes，去掉行尾 CR/LF 后必须为 32..=512 bytes 的可打印 ASCII 字母/数字/`-_.~+/=`。不从 argv、环境变量、配置字段、模型输出或事件读 token。
  - `--operator-actor NAME`：显式 actor 标签，必须通过 Host 既有有界 ASCII audit token 规则（非空、≤96 bytes）；它由 Host 写入 `tool.task_confirmed` / `tool.task_released` / `tool.quarantine_resolved` 事件。
  - 诊断用 `--operator-harness --self-test`（必须同时给全上述三选项）用确定性的进程内 `RecordingDevice` 替代浏览器适配器，真实 `hr-host` 仍走配置/注册/启动等待/live loop/shutdown；它仅用于无 Chrome 的 headless 正例，不是正常操作或默认路径。
  - 三个选项必须一起出现；重复、部分给出、与 `--recovery-check` / `--recovery-resume` 或只读 CLI 模式混用都是 typed config error。选项不完整、模式混用、token 文件/格式错误在任何设备或正常 Host 循环启动前拒绝（token 文件只在配置与模式检查通过后读取，错误不包含 token 内容）；actor 非法或回环端口绑定失败由 `OperatorRuntime::start` 在进入 live loop 之前返回，已启动的资源由 RAII 关闭，stdout 仍未宣布 run。
- 启用成功后 stdout 多一行 `hr-host: operator http://127.0.0.1:<实际端口>/operator/v1`（无 token），live 最终 JSON summary 多一个可选的 `"operator"` 字段；未启用时旧输出结构不变。关闭/退出时先停止接受请求并撤销 capability，再进入 drain；drain 不再处理 operator 请求。

## 2. Capability 与线程边界

- `OperatorRuntime::start(&mut Host, actor, token, port)` 在 **Host 控制线程** 调 `Host::authorize_any_task_operator(actor)` 铸造 `AnyTaskOperator`，并仅保存在 `OperatorRuntime` 的私有字段；网络 accept/连接线程只读写有界 HTTP bytes，经有界队列转交原始请求，不持有 Host、capability 或 token。
- `hr-host` 在启动 scene 等待循环与 live 主循环都在同一控制线程调用 `OperatorRuntime::poll(&mut Host, now)`（启动等待每次迭代在 `poll_device` 旁服务已排队的 operator 请求）；其内部校验 token / Host / Origin / 请求模式后才调用 `Host` 既有公开生命周期方法。不存在 HTTP worker 直接改账本的路径。请求会唤醒主循环；运行时 poll 只取已有完成请求，不驱动 Host 步进或设备效果。
- 待处理请求的回复由一把原子状态机握手：worker 的 5 秒回复等待超时后 CAS `WAITING→CANCELED` 才能回 `503 OperatorUnavailable`；Host `poll` 必须先 CAS `WAITING→HANDLED` 才可调用 `handle`。二者恰有一个成功。若 Host 已在超时前取得所有权，worker 不再返回 503，而是等待并转发权威的实际响应；若 worker 取消成功，之后迟到的 `poll` 只丢弃请求（不清账本、不发 `operator.access/refused`、不发工具成功事件）。shutdown 也先 CAS 成 canceled，再给尚未处理的请求回 unavailable。
- `OperatorRuntime::shutdown` 关闭 listener、清空待处理请求、调用 `Host::revoke_any_task_operator` 并手动 volatile 覆写 token 缓冲的容量后释放。Drop 再做线程/缓冲收尾。token 文件读取的校验错误、格式错误、`OperatorRuntime::start` 的 `InvalidToken/InvalidActor/Bind` 错误，以及 `hr-host` 在 prepare/device/Host 失败前的早退，都会先擦除已读 token（drop guard）；正常解析的 Authorization 头值、临时 header 行和取消丢弃的请求也在处理/丢弃前擦除。此类擦除是本进程 heap 的尽力而为、不是硬件级安全擦除或对内核/传输副本的保证。capability 本来就不在 checkpoint 里；重启必须重新显式配置/授权。

## 3. 传输与鉴权（本机 native 客户端，不是浏览器 API）

- 只监听 `127.0.0.1`，accept 后再次检查 peer IP 为 loopback；仅一个 `POST /operator/v1`，JSON 请求体 ≤2048 bytes。请求行 ≤2048 bytes、≤32 headers/4096 bytes、≤2048 body。**从连接开始读取起只有一个绝对 3 秒总 deadline**：连接读取使用 nonblocking socket，每次 `fill_buf`/`read` 只消费已到达的字节，空读立刻得 `WouldBlock`；读循环直接比较同一个 `Instant` 墙钟 deadline，仅在不越过 deadline 的前提下做 ≤2ms 的有界等待重试，并在读取后复核时钟。收到零散字节不重置也不延长预算，到点即回 `408 RequestTimeout`（或连接断开），worker 槽位由 RAII 释放。此设计不依赖 `SO_RCVTIMEO` 的逐 syscall 超时（在 Windows 上仅重设该 socket option 未能让持续滴流的阻塞 recv 按绝对期返回）；响应写出前恢复 blocking + 3 秒写超时。逐字节慢滴（slowloris）持续占满连接的路子被这一墙钟预算约束。活动连接 ≤16、待处理队列 ≤32；不足上限的连接仍可获 `503 OperatorBusy`，到 deadline 后槽位收回。超限/超时/framing 错误的 JSON 在 worker 层返回，不触达 Host 也不产生 operator 审计事件。
- 必须同时满足：恰好一个 `Host: 127.0.0.1:<实际端口>`（或 `localhost:<实际端口>`，80 端口可省略）、**没有任何 `Origin` header**、恰好一个 `X-HRT-Operator: 1`、恰好一个 `Authorization: Bearer <token>`。token 用长度与逐 byte 异或常量时间比较；不读 query/cookie/URL 凭据。
- 拒绝任何带 `Origin` 的请求（包括同回环 origin）：这是给本机 CLI/受信嵌入者的 native 通道，不暴露 CORS/preflight、HTML 或脚本 UI；浏览器页面不能借用户已有会话调用它。Authorization 不是简单请求头，且没有任何 `Access-Control-Allow-*`。
- HTTP framing 解析先于 method/path 路由：必须存在唯一、纯数字且在 usize 范围的 `Content-Length`，且不得带 `Transfer-Encoding`。因此**没有/非法 Content-Length 的** `GET /operator/v1`、`OPTIONS`、`POST /estop` 等先得 worker 的 `400 InvalidContentLength`（无 `operation` 字段、无审计），不是 405/404；带合法 Content-Length 的未支持 method/path 才进入控制线程，分别得 `405 MethodNotAllowed` / `404 NotFound` 并审计。operator 运行时不接管也不调用 `Signals::estop`；任何 `/estop` 形态都不会停止 Host 或直接做 `Released`/改变账本。
- Worker 层的坏 framing、缺/非法 Content-Length、超长行/头/体、畸形请求行、读取超时、容量不足等直接回 4xx/503 JSON，不进入 Host 也不产生 operator 审计事件；正常 framing 进入控制线程后的请求才走同一套固定错误码与审计。

## 4. 封闭的请求模式（无自由文本/模型 payload）

所有字段名、长度与类型封闭；多余字段、缺失字段、非整数 u64（负数/浮点/字符串）、未知 `op`/`resolution` 一律 `400 InvalidRequest`。请求不携带自然语言指令、坐标、脚本或权限。

| `op` | 必需字段（除 `op` 外） | Host 调用/语义 |
| --- | --- | --- |
| `list` | 无 | `Host::any_quarantined()`，按账本既有顺序列出全部当前隔离项，数量受 64×64 上限约束 |
| `stats` | `task_scope`, `task_id` | `Host::any_task_stats(TaskKey)` + `Host::any_task_in_flight(TaskKey)` 只读：`consumed`/`quarantined`/`last_active_us` 取自前者，`held` 取后者（**所有 Scene** 的存活预留数，含旧 Scene 尚未结算者）；仅当 `consumed==0`、`quarantined==0`、`held==0` 且 `last_active_us==null` 才视为 `404 UnknownTask` |
| `confirm` | `task_scope`, `task_id` | `Host::any_task_confirm(capability, task, now)`；成功发既有 `tool.task_confirmed`；`held`/`InFlight` 覆盖所有 Scene 的活预留（见 §5），有 quarantine 或无 consumed 时按核心枚举拒绝 |
| `release` | `task_scope`, `task_id` | `Host::any_task_release(capability, task, now)`；成功发既有 `tool.task_released`；任一 Scene 有 held 时 `InFlight` 且不动账本 |
| `resolve` | `task_scope`, `task_id`, `member_namespace`, `member_object`, `member_generation`, `resolution: "released" \| "consumed"` | `Host::any_task_resolve_quarantine(capability, task, identity, Resolution, now)`；只处理指定 task 下 quarantined 的该 identity，成功发既有 `tool.quarantine_resolved` |

所有 ID 为 JSON 整数且必须由 `Value::as_u64()` 精确落入 `u64`；task 身份是 `TaskKey{scope,id}`（id 为既有 task hash），member 身份是 `Identity{namespace,object,generation}`。wire 层不接收原始 task 文本，调用者自行按 `host::program::tools::task_hash` 计算 task id。

### 响应

- 成功统一 HTTP 200 `{"ok":true,"operation":"...",...}`：
  - `stats`: `task_scope`,`task_id`,`stats:{consumed,quarantined,held,last_active_us}`；`held` 是 operator 视图的**跨所有 Scene** 存活预留数，不是 `LedgerStats.held` 的当前 Scene 子集。
  - `list`: `count`,`entries:[{task_scope,task_id,member_namespace,member_object,member_generation,quarantine_reason,since_us}]`；`quarantine_reason` 是既有事件同形闭集 `uncertain` / `success_without_device_success` / `no_device_report` / `unconfirmed`。
  - `confirm`: `decision:"Confirmed"`,`consumed`。
  - `release`: `decision:"Released"`,`consumed`,`quarantined`。
  - `resolve`: `decision:"QuarantineResolved"`,`resolution:"released"|"consumed"` 及该 member 的数值 ID。
- 进入控制线程的拒绝统一 `{"ok":false,"operation":"...","error":"<固定码>"}`（`operation` 是控制线程已解析/路由到的固定操作词或 `unknown`），不 echo 请求字段/原文/token。**Worker 层直接拒绝例外**：`400 BadRequest` / `400 InvalidContentLength` / `414 RequestLineTooLong` / `400 HeadersTooLarge` / `408 RequestTimeout` / `413 BodyTooLarge` / `503 OperatorBusy` / `503 OperatorUnavailable` / `403 ForbiddenPeer` 等是 `{"ok":false,"error":"<固定码>"}`，**没有 `operation` 字段**，也不写 operator bus 审计；它们不是成功/控制线程拒绝的统一形状。HTTP/error 映射（控制线程）：
  - `401 Unauthorized`（缺/坏/重复 token，或已撤销 capability）；`403 ForbiddenHost` / `InvalidHost`(400) / `OriginNotAllowed` / `ForbiddenOperatorHeader`；`404 NotFound` / `MethodNotAllowed`(405) / `400 InvalidRequest`。
  - `stats` 不存在 task：`404 UnknownTask`。
  - 核心 `AnyTaskRefusal` 的 wire 码保留 Rust 变体拼写：`InFlight`, `Quarantined`, `NotQuarantined`, `NothingToConfirm`, `NothingToRelease`, `NoActiveSet` 等；除 `Unauthorized`(401)、`InvalidActor`(400)、`NoActiveSet`(404) 外为 `409 Conflict`。

## 5. 处置语义（严格复用 #161）

- **跨 Scene 的 `InFlight` 口径（N1 修复）。** 场景切换/`seal_scene` 后，旧 Scene 的 reservation 在回执或超时按 `Stale` 结算前仍是活预留；它不进入新 Scene 的隔离，也不计入 `LedgerStats.held`。operator 的 `confirm` / `release` 在到期检查之后按该 TaskKey 在**所有 Scene** 的存活 reservation 守门：只要仍有一个（包括旧 Scene 的）未结算，就返回 `409 InFlight`，不清 recovered consumed/quarantined、不写账本、不发 `tool.task_confirmed`/`tool.task_released` 成功事件。旧 Scene 预留按回执或超时结算为 `Stale` 后不再计入，此时显式处置才可清 recovered 围栏。核心 `Host::any_task_stats(task).held` / `LedgerStats.held` 仍只数当前 active Scene（同时用于新 Scene 的 reserve/quarantine capacity，旧 Scene 预留不会阻塞新 Scene 预留）；`Host::any_task_in_flight(task)` 与 operator HTTP `stats.held` 返回跨所有 Scene 的存活数，二者口径不同且均有明确 API/字段，绝不出现 operator `stats.held=0` 而 gate 报 `InFlight`。
- `confirm` 只在无 quarantine、无**任何 Scene** 的 in-flight 预留且有 consumed 时成功；有活预留（任意 Scene）时优先返回 `InFlight`，否则有隔离时返回 `Quarantined`，均不改变账本。成功只是把该逻辑 task 的 consumed key 释放，之后新的显式调用可以重新使用同一 TaskKey；不会发设备动作。
- `resolve Released` 只解除该 member 的隔离。**不会自动重试/重放**：必须下一次显式 `any` 调用才可重新选同一 member。`resolve Consumed` 把该次不确定结果记作已发生并继续去重：下一次显式调用跳过该 member，选下一个。
- `release` 在任一 Scene 有 live reservation 时始终 `InFlight` 且不修改账本、不发事件；ledger 到期/回执先按既有规则处理。成功清除该 task 的 consumed/quarantine，发既有 `tool.task_released`，不重放。
- 所有已由 Host 处理的成功/拒绝均走现有 bus（没有第二账本）：成功读/处置追加 `operator.access`（`actor`,`operation`,`result:"ok"`,可有 task/decision）；所有控制线程拒绝追加 `operator.refused`（`operation`,`reason`,`authenticated`，已认证时带 `actor` 与 task 数值）。被 reply 超时取消而跳过的 pending、worker framing/容量/读取超时拒绝均不追加任何 operator 事件、不调用 Host、不改账本。事件不含 token、Authorization、请求体原文或自由文本。生命周期成功另外保留原 `tool.task_confirmed` / `tool.task_released` / `tool.quarantine_resolved` / `tool.quarantined` 事件；durable audit/journal 对 `Other` kind 的脱敏规则照旧。

## 6. 验证入口与边界

- Headless 合成集成测试：`cargo test --manifest-path kernel/Cargo.toml --test any_operator_control -- --test-threads=1`（recording device + 合成候选/External caller；无 Provider/Chrome）。覆盖真实 loopback TCP 的：未启用时无 operator 审计/控制效果且正常 quarantine 保持；真实 `hr-host` 二进制拒绝不完整 opt-in 且 stdout 为空；**真实 `hr-host --operator-harness --self-test` 进程用 RecordingDevice 启动、announce 不含 token 的 loopback endpoint、授权 `list` 得 200、最终摘要/标准输出/stderr 不含 token、退出后 listener 已关闭**；授权 stats/list 的 reason/since；有 quarantine 的 confirm 得 `Quarantined`；resolve Released 不自动重放、下一次同 selector 显式调用才重选；resolve Consumed 保持去重（下一次**无过滤/包含第二成员**的显式调用跳过已消费 member1 选 member2，证明不是只靠 ids:[1] 把第二次调用挡空）；release held 得 `InFlight`、成功发 `tool.task_released`；坏 token/缺 header/坏 Host/Origin/坏 schema/未知 task/超长 body、缺 Content-Length 的 GET/OPTIONS/POST estop 拒绝；**逐字节慢滴请求行在绝对 3 秒 deadline 返回 408、16 条慢连接填满后合法请求先 503 OperatorBusy、deadline 后自动恢复 200；pending reply 等 5 秒超时回 503 后迟到 Host poll 返回 0 且账本/quarantine/last_active/acts/审计无变化；32 headers 被接受而 33 个、单行超长或总字节超 4096 的 headers 得 400 HeadersTooLarge、请求行超 2048 得 414 RequestLineTooLong（均在 worker 层拒绝且无审计事件）；Host 已 CAS HANDLED 后 worker 越过 5 秒回复等待仍转发权威响应（`operator::tests`）；缺/重复 `Host` 得 400 `InvalidHost`，重复 `X-HRT-Operator` 得 403 `ForbiddenOperatorHeader`，重复 `Authorization` 得 401 `Unauthorized`，错误端口 `Host` 得 403 `ForbiddenHost`，且不产生 `operator.access`/设备动作；文档允许的 `Host: localhost:<实际端口>` 得 200 `list`**；审计事件不含秘密。
- N1 回归（`kernel/tests/any_ledger_recovery.rs` 的 `operator_in_flight_gates_cover_sealed_scene_reservations_of_recovered_fences`）：durable Host 写入两个 consumed 任务 → 新 Host 恢复 sticky consumed 围栏 → 新 Scene 为同 TaskKey 发起并 hold 预留 → 切到下一 Scene 但旧 Scene 预留仍未结算 → 真实 loopback `stats` 报 `held=1`/`consumed=1`，`confirm` 与 `release` 都 409 `InFlight`，核心 `LedgerStats.held=0` 而 recovered consumed 保留且无成功事件/设备动作 → 旧预留回执按 `Stale` 结算后才 `confirm` 成功清掉第一把围栏；另一把用同样窗口验证 `release` 成功，均不重放。
- 该套测试是控制面黑盒（raw TCP bytes）加真实 Host/RecordingDevice 的 headless harness；二进制正例走真实 `hr-host` 的 `--operator-harness --self-test` 诊断路径和实际 live loop（不是只调用库 runtime）。它没有运行 Chrome、真实 Provider 或真实 OS 输入，也不替代独立安全审查/CI/最终树验证；完整浏览器场景仍需单独 live 验证。
- 剩余边界：这是 async 的既有 bus 审计，不是独立 durable operator 账本；启用前的拒绝（进程未监听）不产生事件；worker 直接拒绝未审计如上。token 文件的操作系统 ACL/轮换由部署者负责；本模块只做有界读取、常量时间比较与自愿的进程内缓冲覆写，不承诺清除 OS/硬件/分配器副本。本切片不实现 Any ledger 的 checkpoint 恢复（另属 W5-4），不改变 quarantine/reason/TTL/Claim 规则。
