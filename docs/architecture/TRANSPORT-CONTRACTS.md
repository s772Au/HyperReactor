# 模型传输层能力与协议契约（设计草案，待 D-05 决策）

状态：2026-12-31 草案，作为协作 Issue [#493](https://github.com/s772Au/HyperReactor/issues/493) 中 D-05（Responses/Chat Completions/Messages 等传输适配的优先级与真实供应商边界）的讨论输入，**不是已生效承诺，也不是协议实现优先级**。在架构负责人/维护者明确 D-05 前，本文件不授权改变任何生产传输、路由、配置形状、事件、错误文案、重试/超时/取消语义，也不新增真实网络或付费调用；这些变化仍需单独 PR、离线证据与独立复核。

输入与基线：`docs/architecture/PHASE2-ROADMAP.md` §2/P2-2、§6 与 §7/D-05；`docs/architecture/BASELINE.md` 的传输/公开面基线与 `docs/TRANSPORT.md`（当前实现文档，草案期间被在途 PR #267/#417 占用，本文件不修改它）；`kernel/src/transport/` 与 `kernel/tests/transport.rs`。本草案分支基于 `origin/main` `7fcf699`（2026-12-31 快照；编写期间主线从 `8f98a3a` 继续推进到该提交，占用以开工时实际树为准）。常量、测试名与在途占用以实际树为准，本文件不随主线自动更新。

## 1. 目的与范围

- 把“模型传输层”的共享要求定义在**能力/协议契约**层，而不是在 `host/`、`transport/http.rs` 或路由里按供应商名堆叠 `if` 特例。
- 为 Responses、Chat Completions、Messages 等协议定义同一套：流式事件、帧/字节上限、取消、超时、错误脱敏、不重试/保守失败的契约层次与离线一致性测试接口。
- 不决定：协议实现优先级、各协议的具体端点/模型/价格、认证协议细节、真实供应商验收周期；这些属于 D-05 与维护者决策。
- 基线事实：当前主线只有 Responses 风格的事件映射（`kernel/src/transport/events.rs`）和按 `(provider, model)` 选择端点的 `ModelRouter`；Chat Completions 与 Messages 尚未在主线上实现。在途 #267/#417 触碰 `transport/`、`host/config.rs`、`docs/TRANSPORT.md` 与相关测试；本草案只描述边界与测试接口，不评价或依赖其未合入代码。

## 2. 现有契约事实（基线快照）

### 2.1 入口与类型

- `ModelRequest`：`model`、`provider`、按序 `input`（Responses 形状的输入项）、可选 `tools`/`tool_choice`/`instructions`/`effort`/`max_output`，以及恒为 `true` 的 `stream` 字段；传输层仅支持流式。
- `ModelTransport` trait：`stream_into(req, cancel, sink)` 立即返回，阻塞工作在传输层线程；默认 `route_ok`/`check_request`/`capabilities` 不拒绝、无声明，单端点测试替身依赖这些默认值；`supports_shared_dispatch` 默认 `false`；`sends_tools` 默认 `None`（未知，不猜测）；`check_dispatch` 默认还原为 `check_request`；`stream` 是只收集事件的便捷包装。
- `TransportEvent`：`TextDelta`、`ItemAdded`、`ItemDone`、`FunctionArgsDelta`、`FunctionArgsDone`、`ReasoningDelta`、`Completed{usage}`、`Failed{error}`、`Cancelled`、`Other{event,data}`。流以恰好一个终态事件结束（`Completed`/`Failed`/`Cancelled`），随后通道关闭；只有请求自身的 `CancelToken` 取消产生 `Cancelled`，上游错误即使文案含“cancelled”仍是 `Failed`。
- `EventSink`：事件发送前计数、发送后唤醒宿主；最后一个克隆销毁时关闭通道并唤醒宿主。有界 sink 为非阻塞队列（事件数、单事件字节、排队总字节上限），超限时永久关闭并标记 `overflowed`，宿主得到有界前缀 + 关闭无终态的类型化失败，绝不静默截断为 `Completed` 成功。
- 路由：`ModelRoute { provider: ProviderConfig, capabilities: ModelCapabilities, transport }`；`ModelRouter` 按 `(provider, model)` 匹配，缺失路由或 provider 校验失败在开流前拒绝，不向另一端点或默认账号回退，并转交 `check_dispatch`/`supports_shared_dispatch`/`sends_tools`/`capabilities` 到选中路由。
- 能力：`ModelCapabilities { text, image, video, audio }`，默认 `legacy()` 为文本/图像/视频开、原始音频关。
- 预检与请求构造：`ProviderConfig` 携带端点、允许模型/推理强度、输出上限、工具策略与连接/响应/流/空闲超时；内置预设的当前超时值见 `docs/TRANSPORT.md`，属于配置而非所有协议的统一常量。被拒绝的请求（未知 provider、`stream=false`、模型/强度不在白名单、超过输出上限）在打开流前失败。关闭工具转发不能静默丢弃活跃 Functions（`transport.rs::disabled_tool_forwarding_cannot_silently_drop_active_functions`）。

### 2.2 已固定的关键不变量（Responses 基线证据）

| 维度 | 当前事实与代表性测试 | 对新协议的要求（建议） |
|---|---|---|
| 唯一终态 | 流恰好一个 `Completed`/`Failed`/`Cancelled`，之后事件忽略；`events_after_completion_are_ignored`、`a_cancellation_is_not_an_upstream_failure` | 必须保持；协议特有“结束原因”映射到三者之一，不发明第四种终态 |
| 帧与流上限 | SSE 默认 `max_line_bytes = 1 MiB`、`max_data_bytes = 4 MiB`；pump 默认 `max_stream_bytes = 4 MiB`、`drain_limit = 64 KiB`；超限为明确错误：`framing_limits_and_invalid_utf8_are_errors`、`stream_size_and_drain_limits_are_enforced` | 必须在缓冲前应用有界上限；超限/截断保守失败，不视为完成、不重试 |
| 事件映射 | 认识的事件必须带合法 JSON；未知事件进 `Other` 不中断；工具调用完成只发一次 `FunctionArgsDone`；推理不进入文本；见 `kernel/tests/transport.rs` 事件表与 `documented_event_table_matches_the_mapper_and_the_archive` | 每个协议需给出独立、完备的映射表与夹具；不得把协议错误或未知关键事件静默当作成功 |
| 取消 | `CancelToken` 分离请求与确认；取消终态是 `Cancelled`，停止读取后 `acknowledge`；迟到的取消不得打断同 lane 下一次请求；`cancel_ends_a_blocked_in_memory_stream`、`a_late_cancel_cannot_interrupt_the_next_request_on_the_same_lane` | 必须走同一请求/确认语义与 lane 隔离，不新增自带重试或后台发送 |
| 超时 | 连接/响应/流总/空闲超时由 `ProviderConfig` 定义并映射到阶段预算；读超时映射为 `Failed { error: "read timeout" }`；`read_errors_and_timeouts_end_the_stream` | 超时是保守失败，不是重试触发器；协议特有超时字段必须在能力/配置层显式声明 |
| 不重试与连接处置 | 没有重试和退避；失败/取消的请求不归还连接、丢弃 lane；被 interrupt 打断的读会重试但在上层仍只得到一次终态；`interrupted_and_failed_requests_discard_their_lane` | 默认不重试；将来若要重试，必须有独立决策、预算与可观测语义，不能藏在适配器内 |
| 错误脱敏 | `HttpTransport`/`HttpRequest` 的 `Debug` 只打印 `<redacted>`；错误片段截断到 200 字符并把密钥替换为 `[redacted]`，传输层再替换所有失败文本；`the_credential_is_absent_from_debug_output_and_errors` | 新协议的错误/调试/日志输出必须复用同一脱敏边界，不把原始请求体、认证头或密钥带入错误文本 |
| 预检与模态 | `route_ok`/`check_request` 在不打开连接的情况拒绝不满足路由规则的请求；宿主据 `capabilities` 检查文本/图像/视频/音频模态；不支持模态在组装/发送前显式失败 | 每个适配器需声明能力与失败方式；“未知”不能被当成支持，默认保守拒绝或退回旧能力需有文档 |
| 共享图像槽 | 只有显式选择加入 `supports_shared_dispatch` 的路由收到共享槽，其余一开始就组装完整 owned 字符串；路由器只委托选中路由；`HttpTransport` 支持共享分发 | 新协议需明确是否支持共享分发；不支持时保持 owned 路径，不能半途还原/丢失图像 |
| 工具转发策略 | `sends_tools` 返回 `Some(true/false)` 或未知 `None`；影子校验只接受 `Some`，不猜测自定义传输策略 | 适配器应报告真实 wire 是否携带 tools/tool_choice；未知时上层保持保守 |

## 3. 契约分层（规范草案）

### 3.1 能力声明层

1. 每条路由必须声明它接受的输入模态（`ModelCapabilities`）以及真实 wire 工具转发策略（`sends_tools`）；未声明或未知不视为支持。
2. 新增协议特有字段（如协议版本、reasoning 字段、缓存/用量回执）先作为契约扩展提出，默认值必须保守；配置形状改变走现有 `FIELDS`/contract 生成与文档同步流程。
3. 协议模式（`inference::Protocol` 的 Functions/Compact/Symbols）是宿主输出/解析语法，不等同于供应商 wire 协议；两者不得混用为同一个“能力”。

### 3.2 请求与 wire 适配层

1. 一个 `ModelRequest` 到协议请求体的翻译必须显式列出字段映射：模型、系统/开发者/用户消息、文本/图像/音频内容、工具定义、工具选择、指令、推理强度、输出上限、流式标志。
2. 协议不支持但请求需要的功能必须在打开连接前明确拒绝；不得静默丢弃活跃工具、把图像降级为文本或改写用户内容。
3. 供应商差异归入 `ProviderConfig`/路由能力，不进入宿主或通用 pump 的供应商名判断。

### 3.3 流事件与上限层

1. 每个协议定义完整映射表：协议事件 → `TransportEvent` 或 `Other`；协议终止原因 → `Completed`/`Failed`/`Cancelled`。
2. SSE/JSONL/分块编码等增量解析必须具备行、事件、总流、排空与队列上限；任何超限、非法 UTF-8/JSON、截断或提前 EOF 都保守失败，不产生虚假 `Completed`。
3. 工具调用参数增量与完成严格一次；协议特有 reasoning 不得混入正文。
4. 有界下游队列溢出必须 fail-closed，不得丢弃事件后继续表现为成功。

### 3.4 取消与超时层

1. 取消只通过请求自身的 `CancelToken` 触发，返回 `Cancelled` 而非 `Failed`；取消后确认（ack）并关闭通道，之后不得再发事件。
2. 连接/响应/流/空闲超时均映射为 `Failed` 或取消；默认无重试、无退避，失败与取消都丢弃当前 lane/连接。
3. 迟到取消与下一请求隔离；取消不得要求等待共享池锁。

### 3.5 错误与敏感信息层

1. 调试输出、错误文本、日志与回执中不得出现认证头、密钥或完整请求体中的敏感字段。
2. 错误片段有界，且经过与现有 `[redacted]` 相同的替换；协议错误负载不可信，不能直接拼成未脱敏的大段文本。

## 4. 共享离线一致性测试接口（建议，本草案不实现）

### 4.1 夹具形态

- 建议在 `kernel/tests/support/`（或既有共享测试 helper 位置）定义一个无网络、无真实密钥、无新依赖的契约夹具模块；具体文件位置在实现 PR 中重抓占用后确定。
- 输入：被测适配器/工厂、协议能力声明、预先录制的本地字节流或事件脚本、请求夹具、预期终态与断言选项。
- 断言层只依赖公开契约（`ModelTransport`、`ModelRequest`、`TransportEvent`、`CancelToken`、`EventSink`、`ModelRouter`）或已公开的测试后端接口；不得为测试而临时放宽生产检查。
- 每个协议适配器 PR 增加本地合成夹具与映射表测试，不复用带真实账号、真实页面文本或密钥的录制内容。

### 4.2 契约测试组（建议编号，供后续 PR 引用）

| 组 | 覆盖契约 | 典型断言 | 状态/Responses 既有证据 |
|---|---|---|---|
| T-01 | 路由与能力预检 | 未知 provider/model、错误 effort、超 caps 输出在开路前失败；无回退到其他端点 | 已有（`transport.rs`、`docs_model_routes` 等；新协议需复用） |
| T-02 | 请求拒绝不发出 | 非法请求不调用后端工厂、不发任何事件；工具不能静默丢失 | 已有（`requests_outside_the_contract_are_refused`、`disabled_tool_forwarding_cannot_silently_drop_active_functions`） |
| T-03 | 事件映射完整性 | 每个夹具事件映射到预期 `TransportEvent`；未知事件进 `Other`；推理不进文本 | Responses 已有；Chat Completions/Messages 待实现 |
| T-04 | 工具调用恰好一次 | 参数增量与完成序列只产生一次 `FunctionArgsDone`，重复完成被抑制 | Responses 已有；新协议需按协议夹具复测 |
| T-05 | 帧/流/队列上限 | 行/事件/总流/排空/有界 sink 超限均明确失败，无虚假完成 | Responses 已有（SSE/pump/有界 sink 单测）；新协议需覆盖其编码上限 |
| T-06 | 取消与确认 | 阻塞流取消得到唯一 `Cancelled`、通道关闭、`wait_acknowledged` 真实为真、无第二终态 | Responses 已有（`cancel_*`、`a_cancellation_is_not_an_upstream_failure`） |
| T-07 | 迟到取消隔离 | 旧取消不命中同 lane 下一请求/已完成后请求 | Responses 已有（`a_late_cancel_*`、`a_cancel_after_completion_*`） |
| T-08 | 超时与保守失败 | 读超时/响应超时/流超时→`Failed`，不重试、不发出新请求 | Responses 已有局部（内存流/假后端）；真实网络超时不测 |
| T-09 | 错误与密钥脱敏 | Debug/错误片段不含密钥、长度有界、替换为 `[redacted]` | Responses 已有；新协议需覆盖认证头与错误负载 |
| T-10 | 共享分发与工具策略 | 仅 opt-in 路由收到共享槽；`sends_tools=None` 不猜；路由器委托一致 | Responses/`ModelRouter` 已有部分；新协议需声明能力 |
| T-11 | 截断/提前 EOF | 不完整事件/流结尾明确失败，不产生 `Completed` | Responses 已有（`stream_cut_*`、`maint_wire_transport`） |
| T-12 | 绑定与不重放 | 有界 sink 溢出/丢弃接收方/关闭后不重放旧事件，不把溢出报成功 | Responses 已有（`EventSink` 相关测试）；新协议沿用同一 sink |

说明：T-02..T-07/T-11 的 Responses 证据来自 `kernel/tests/transport.rs` 与 `maint_wire_transport.rs` 的现有测试；它们证明基线该传输实现的不变量，不证明未来 Chat Completions/Messages 适配器。尚未能确定性运行的项（例如不同 OS/真实网络/真实供应商超时）不得填成 V；按 `docs/architecture/TRUST-BOUNDARIES.md` 的 V/R/N 口径记录。

### 4.3 协议特有夹具内容

每个新协议至少提供离线夹具覆盖：

1. 请求体字段/角色/内容部分/工具定义与选择/推理强度/输出上限的精确形状；
2. 文本增量、工具参数增量与完成、推理内容、用量/缓存回执、错误事件、未知事件、终止原因；
3. 协议自身分帧（SSE 事件/JSON 分块/行协议）在任意切块与截断下的行为；
4. 图片/音频/视频等模态的请求表示与不支持时的拒绝；
5. 认证头/diagnostic 中的密钥脱敏。

### 4.4 执行与证据

- 新协议及共享夹具 PR 使用离线 `cargo test` 运行，记录精确目标、测试名、命令与退出码；不调用付费接口，不把本地夹具写成真实供应商证据。
- 是否把新增测试目标接入 `npm test`/CI 由维护者在占用与成本确认后单独决定；本设计不修改 `package.json`、工作流或草稿工作流。

## 5. 新协议适配器评审清单（建议）

1. 能力声明：输入模态、工具转发策略、流式/取消/超时/共享分发支持与否，均有默认保守值和文档。
2. 请求映射表：完整列出 `ModelRequest` → wire 字段与反向不支持项；非法请求在开流前拒绝。
3. 事件映射表：协议事件 → `TransportEvent`，终止原因与错误事件有明确映射；未知事件不误报成功。
4. 上限与失败：行/事件/总流/队列上限在缓冲前生效；超限/截断 fail-closed；不重试。
5. 取消与确认：复用 `CancelToken` 请求/确认，无第二终态，迟到取消隔离。
6. 脱敏：Debug/错误/日志不含密钥或原始敏感负载，错误片段有界。
7. 离线证据：T-01..T-12 中适用组逐项有夹具或明确记录 R/N；不拿 Responses 证据替代新协议。
8. 协作与文档：重抓开放 PR 占用；同步对应 `docs/` 实现文档与 `docs/CONFIG.md` 字段/生成契约（如涉及）；不修改他人占用文件；真实环境验证另列授权与预算。

## 6. 与现有文档及在途 PR 的关系

- `docs/TRANSPORT.md` 是当前 Responses 实现与测试的权威说明，本草案不复制其全部细节、不修改该文件；D-05 有结论或 #267/#417 合入后，应由新的独立 PR 把已接受的契约写入实现文档/协议文档，保留 D-05 决策链接与基线 SHA。
- 现有 `kernel/tests/transport.rs` 含“文档测试计数”断言，新增 Responses 测试不能绕过对应文档同步；新协议测试应放在其自身目标或共享夹具中，避免与在途文件冲突。
- 本草案只作设计输入；任何传输行为、协议、配置、超时、脱敏、重试或公开 API 变化都要等 D-05 方向明确后单独 PR、补离线测试与独立复核。

## 7. 待 D-05 决策的开放问题

1. Responses、Chat Completions、Messages 的实现优先级与首批覆盖的端点/模型是什么？是否先只做文本+工具，再扩展图像/音频/视频？
2. Chat Completions 的 function/tool 调用、流式参数字节增量与终止原因如何映射到 `TransportEvent`？是否要求与 Responses 达到工具调用完全对等？
3. 各协议的模态表示（图像 URL/内联、音频/视频分块、内容数组/字符串）与不支持模态的拒绝发生在组装前还是预检时？移动端能力声明的默认值如何定？
4. 推理强度/instructions/输出上限/用量与缓存回执在各协议如何映射？不支持时拒绝还是忽略（不得静默改写）？
5. 超时默认值按供应商预设还是协议推荐值？未来是否需要任何重试/退避（若需要，预算、退避、可观测与安全复核如何约定）？
6. 各协议认证头/凭据方案如何纳入现有 `ProviderConfig`/密钥读取与脱敏边界，避免在适配器里硬编码供应商分支？
7. 真实供应商/付费接口验证是否只做人工授权验收？证据模板、预算上限与失败样本保留要求是什么？
8. 共享离线契约夹具的最终位置、维护者与是否进入默认测试入口（以及是否需要修改公开 `testing` API）？

## 8. 回滚

本文件为纯设计草案：不改生产代码、配置、传输行为、公开 API、计时或安全策略；若决定不采用，直接删除本文件即可，无数据/格式迁移。被 D-05 采纳的部分应在后续独立 PR 中实现并回链本文件与决策记录。
