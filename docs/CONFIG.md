# 宿主配置（hr-host）

默认构建启用浏览器、SQLite 和网络传输。嵌入式使用可通过 `cargo build --locked --manifest-path kernel/Cargo.toml --no-default-features` 构建精简内核和宿主。该组合保留内存中的 Trigger、程序调度和权限检查，不创建临时 SQLite 归档。配置中不要指定归档路径、归档模式、持久检查点或 SQL Program。需要归档但不需要浏览器时可追加 `--features sqlite`。没有浏览器编解码器时，预卷仍可生成原始像素结果，不生成 JPEG 请求地址。

精简构建保留 Goals 的数据类型和校验。持久账本及 `hr-host goals`、`hr-host privacy` 操作需要 `sqlite` 特性。未启用时，这两类操作在打开文件或启动宿主之前返回配置错误（退出码 2，`error.code` 为 `sqlite_unavailable`）。

本文是 `hr-host` 配置文件格式的说明。宿主进程读一个 JSON 文档，装配内核、设备适配器、模型传输、程序、面板与事件落盘，登记配置里的 Trigger，然后运行宿主循环。宿主循环本身见 `docs/HOST.md`；Trigger 契约字段见 `docs/CONTRACT.md`；安全策略见 `docs/SECURITY.md`。

`capture.change.*` 配置 frame_change 本地 watcher 的采样预算和可选的语音 Query 锚点。算法、权限与锚点语义见 [CHANGE.md](CHANGE.md)。类型、字段表与校验位于 `kernel/src/host/config.rs`，进程入口位于 `kernel/src/bin/hr-host.rs`。本文的字段表与实现里的 `FIELDS` 表由测试 `kernel/tests/host_process.rs::the_field_table_matches_the_document` 逐行核对，本文两个完整示例由 `the_documented_examples_are_valid` 解析并校验。

## 1. 约定

- **宿主配置文件使用 UTF-8。** 文件开头可以有一个字节顺序标记（BOM），字符串中的同一字符会原样保留。
- **每一节都可省略。** 省略即取默认值，不是“关闭”。唯一的“关闭”写法是显式的：`"model": null`、`"panel": {"port": 0}`。
- **未知字段一律拒绝。** 配置文件里没有的字段名不会被悄悄忽略。
- **相对路径以配置文件所在目录为基准**，不是以当前工作目录为基准。适用于 `device.adapter`、`device.url`（不带协议时）、显式带路径的 `device.node`、`device.user_data_dir`、`device.allow_roots`、`model.path`、`model.key_file`、`obs.dir`、`obs.jsonl`、`programs.managed.root` 与托管源码。`device.node` 使用裸名称（例如 `node`）时保留操作系统的 PATH 查找。
- **Trigger 的宿主字段由宿主给出。** Ring、权限位、owner、锚点写在 Trigger 条目上；契约树里的 `identity.ring`、`identity.owner`、`context.anchor` 也可以给出，两处同时给出且不一致时报错。
- **校验不只报第一条。** 未知字段、类型错误、契约违规、引用不存在的程序或锚点、缺少密钥来源会一起列出，每条一行：`hr-host: config error: <路径>: <说明>`，按路径排序。
- **`kernel` 与 `obs` 是段名。** T04 阶段的旧名 `concurrency`、`observability` 仍然接受；两个名字同时出现时报错。

命令行：

```
hr-host --config <path> [--headless|--headed] [--panel-port N] [--self-test]
hr-host audio-file <path> [--max-chunk-bytes N]
hr-host audio-request --config <host.json> --wav <local.wav> --trigger <T#> --channel <channel> [--feed N] [--max-chunk-bytes N]
hr-host voice-query --config <host.json> (--transcript <text> | --transcript-file <path|->) --utterance-id <ID> [(--transcript <text> | --transcript-file <path|->) --utterance-id <ID> ...] [--confidence <0..1>] [--stdin-timeout-ms <1..=600000>]
```

`audio-file`是只读本地WAV诊断子命令，不读`--config`、不创建Host/model/设备/网络，只在stdout打印有界JSONL chunk长度/SHA摘要及summary/error（诊断decode-only，不是ASR/mic/pacing/正式请求）；契约见[AUDIO-FILE-CLI.md](AUDIO-FILE-CLI.md)。`audio-request`是**显式offline one-shot正式路径**：从配置登记静态授权Trigger，用真实MonotonicClock staging每个真实WAV chunk，经正式`Host::deliver`到内置offline recording scripted transport；仅观察到含该块canonical URL的实际`ModelRequest`才输出成功JSONL。它不启动普通host的adapter/model HTTP/panel/JSONL daemon，不是ASR/mic/pacing；要求script单route、ephemeral archive、checkpoint off、无managed/voice等，见[AUDIO-FORMAL-REQUEST.md](AUDIO-FORMAL-REQUEST.md)。`voice-query`是显式offline trusted-local operator transcript模式：在进程内用真实`VoiceGate::query`构造，经正式`Host::voice_indication` voice lane（保留`voice.enabled`/channel/owner/Ring/权限/RPM/去重/截断原语义）到真实内置`ScriptedTransport`的`ModelRequest`；只有实际请求route及末尾`voice_query` transcript/bounds逐项核验通过才输出`voice_request`和summary，不读mic、不做ASR/TTS、不联网、不新增授权。契约（含重复`--transcript`/`--utterance-id`对的duplicate no-op、UTF-8截断/`empty_after_limit`、disabled/缺inference零请求）见[VOICE-QUERY-CLI.md](VOICE-QUERY-CLI.md)。`--transcript-file <path|->`可代替同一pair的`--transcript`（两者同pair互斥；最多8对，inline/file/stdin可混用按序配对）：普通`<path>`须存在且regular，读取以`MAX_UTTERANCE_BYTES_HARD+1`为硬cap有界，不整读大文件；**literal `-`读stdin**（bounded reader worker thread内`stdin.lock().take(1,048,577)`包`Vec::new()`+`read_to_end`，无metadata/无按大小预分配，经capacity1 `sync_channel`送结果；调用线程`recv_timeout`；每invocation最多一个stdin源，多个`-`在parse阶段usage exit2不读config不建Host不消费stdin；默认不读stdin）；**stdin wall-clock timeout `--stdin-timeout-ms`仅可与literal `-`一起用，否则usage exit2 zeroHost；可选整数毫秒1..=600000闭区间，默认30000ms，只覆盖stdin读取不覆盖config/gate/Host步骤**；超时→typed `transcript_stdin_timeout` exit4零Host零请求，stdout仅一条error JSON（无voice_request/summary）无raw/path；reader helper由`hr-host` main返回exit4后CLI进程退出由OS终止，**不是协作取消/unlock OS read，不承诺严格实时/no-hang；OS suspend/调度可延迟**；daemon/嵌入调用不支持/未测。缺失/目录/无效UTF8/stdin读错/超1MiB等typed exit4零Host零请求，file/stdin错误与输出不回显路径/内容。file内容避免transcript进入argv但仍是at-rest明文（OS权限/备份/内存保护；不加密/匿名化/安全擦除），路径仍在argv；stdin避免正文入argv且CLI不建/落盘文件，但上游pipe producer/源文件/heredoc/父进程/OS内存/swap/日志/审计/终端日志不在CLI控制内；成功stdout只摘要/长度/hashes（SHA非匿名化）。

| 参数 | 作用 |
|---|---|
| `--config <path>` | 配置文件，必填 |
| `--headless` / `--headed` | 覆盖 `device.headless`，仅适用于 `browser` |
| `--panel-port N` | 覆盖 `panel.port`；`0` 表示由系统分配空闲端口（配置文件里的 `0` 表示禁用面板） |
| `--self-test` | 所有配置的 Trigger 登记完成后运行固定 8 秒，然后按优雅停止路径退出并打印摘要；托管程序 120 秒内没有就绪按运行期失败退出。环境变量 `HRT_SELF_TEST_SECONDS` 只供测试调整这段时间。自测是诊断运行，**不产生可恢复 paused 快照**：durable 配置会在 checkpoint 旁写绑定字节/版本的 `.self-test.json` 非可续标记，摘要 `self_test` 的 `resumable:false` 和 guidance 引导用嵌入 `Host::checkpoint_now()`（见 RECOVERY.md §2.1）；`--recovery-check` 对标记拒绝，不把它当恢复点 |

退出码：

| 退出码 | 含义 |
|---|---|
| 0 | 正常停止（Ctrl-C、`--self-test` 到时） |
| 1 | 运行期失败（设备适配器起不来、面板端口被占用、设备进程消失、托管程序部署失败） |
| 2 | 配置错误（命令行、文件、校验、密钥来源读不到） |
| 3 | 紧急停止（Ctrl-Break、面板 `POST /estop`、设备自己紧停） |
| 4 | 仅`audio-file`/`audio-request`/`voice-query`：前者格式/截断无效、raw/decoded超限、bound/output限额、midstream解码失败；`audio-request`配置/权限/限额/实际请求未发生或不匹配等typed拒；`voice-query` gate拒绝（empty/invalid/too-large）、transcript-file/stdin读取拒绝（缺失/非regular/无效UTF8/读错/有界超限等，typed不含路径/内容；多个stdin源是usage exit2）；stdin读取预算耗尽 typed `transcript_stdin_timeout` exit4唯一stdout error零Host零请求（`--stdin-timeout-ms` 非法/无stdin源是usage exit2）、Host voice拒绝（disabled/无权限/channel/empty_after_limit等）、实际Scripted ModelRequest未发生/route或transcript/bounds不符、计数不一致等typed拒。stdout JSON error+stderr，非零failclosed；成功必须有真实offline transport请求，非诊断成功 |

宿主退出前在标准输出的最后一行打印一个 JSON 摘要：`outcome`、`exit_code`、`drained`（优雅停止时在途轮次是否全部结束）、`triggers`、`rounds`、`rounds_committed`、`rounds_aborted`、`effects`、`events`，`device`（`engine` 为适配器 `hello.caps.engine` 原样对象：`channel`、`product`、`version`；旧适配器或进程内诊断记录设备时为 `null`），以及 `model`。`rounds`、`rounds_committed`、`rounds_aborted` 是**同一份 retained 总线快照**的观测：分别计数仍被有界环形缓冲保留的 `round.started`、`round.committed`、`round.aborted` 事件数（`0` 是合法观测；新增两个字段是 additive，不改变既有键、日志、阈值或退出码）。它们**不是 durable 总数或面板投影计数**：`events.dropped` 统计因环满被淘汰的旧事件；若 `events.dropped > 0`，这些保留计数可能低估实际轮次（尤其是早期已终结的轮），应结合按 `host.started.run_id` 分组的 JSONL 或保留能力核对；只有未被淘汰的事件才被计数。

`model.rounds` 与 `model.requests` 来自宿主。`model.admission_charges` 记录累计准入记账次数（含宏内模型请求租约），`model.admission_refused` 记录累计拒绝次数。`model.admission_inflight` 只统计生成摘要时仍占用的普通、语音和突发并发槽。宏内请求沿用调用轮的槽位。旧版 `admission_inflight` 误报累计拒绝次数，可通过是否存在 `admission_refused` 区分。未启用准入限制时，这三个准入计数均为 0。

`effects` 来自本次运行的设备桥，独立于事件日志保留量。`dispatched` 是已派发的效果数，由待回执 `pending`、设备确认成功 `device_applied`、明确拒绝 `rejected` 和结果不确定 `uncertain` 四项组成。`applied` 还包含本地显示等宿主输出。四项无法与派发数或成功总数核对时，`device_applied` 为 `null`。

派发前，设备桥把策略拦截计入 `denied`，把设备不支持、队列已满等其他拒绝计入 `refused`。宿主自动松键等清理请求单独跟踪，`release_failed` 记录清理被拒或关闭时仍未确认的次数。

装配失败不留残留：配置校验、设备启动、托管部署或 Trigger 登记任一步失败，宿主按创建的逆序关掉设备适配器、面板与事件落盘后退出。设备进程树（适配器及其浏览器）放在一个随宿主关闭而终止的作业对象里：适配器来不及关掉的进程，在宿主退出或被杀时一并结束。

### 选择设备启动方式

浏览器、合成桌面、原生 Windows 桌面与自定义 stdio 设备的能力边界见[浏览器与桌面能力矩阵](BROWSER-DESKTOP-CAPABILITY-MATRIX.md)。该矩阵是适配器入口、支持能力和明确拒绝路径的索引。

省略 `device.kind` 时沿用 `browser`。例如，将 `device.channel` 设为 `msedge` 可让随附的 Chromium 浏览器适配器请求该通道。要使用受控 Firefox 适配器，请同时把 `device.adapter` 指向 `browser/firefox-adapter.mjs`，把 `device.channel` 设为 `firefox`，并按 [Firefox 适配器说明](FIREFOX-ADAPTER.md) 设置 `device.allow_roots` 或 `device.allow_origins` 的来源边界。宿主会把这些字段逐项传为 `--allow-root`、`--allow-origin`，适配器必须明确支持这些参数。Windows `hr-host` 在 Firefox Host Job 兼容性完成前会在派发前返回 `capability_unavailable: firefox_host_job`，不会启动适配器。其他浏览器引擎也需要相应的适配器。

随附适配器在 `device.viewport` 为 `native` 时使用浏览器实际的视口和缩放比例。请省略 `device.device_scale_factor` 或设为 `null`。若要指定倍率，请使用固定视口（例如 `1024x768`）或默认视口。自定义适配器仍会收到显式配置的两个参数。

要运行其他受信设备，把现有配置中的 `device` 对象替换为类似 `{"kind":"stdio","command":["./runtime/node","./devices/local.mjs","--label","window one"]}` 的对象。Windows 使用可执行文件路径，例如 `./runtime/node.exe`。也可以直接指定编译好的设备程序。宿主只在启动时从本地配置读取该命令。可执行文件首项支持绝对路径，或按配置目录解析的文件路径。宿主不搜索 PATH，参数逐项传入，设备工作目录为配置文件所在目录。参数可以包含空格，命令中不要放凭据。

- 设备需要实现[适配器协议](ADAPTER-PROTOCOL.md)的 `hello`、场景与回执，并声明实际支持的操作。两种启动方式共用 Trigger、能力检查、释放及急停路径。进程生命周期管理只适用于受信设备。
- `stdio` 不追加浏览器参数。`node`、`adapter`、`url`、`headless`、`user_data_dir`、`channel`、`viewport` 和 `device_scale_factor` 需保持缺省值。启动环境仅保留临时目录、语言、时区与显示会话相关变量，Windows 还保留 `SystemRoot`、`WINDIR`、`ProgramFiles` 和 `ProgramFiles(x86)` 供适配器查找已安装的浏览器。专用运行时路径通过参数显式给出。设备自身的诊断信息应避免包含敏感值。
- 切回浏览器时删除 `command`，恢复原 `device` 配置即可。旧版宿主需要先切回浏览器配置。直接构造 Rust `DeviceConfig` 时可使用 `..Default::default()`，穷尽匹配 `DeviceKind` 时需处理新增的 `Stdio`。

## 2. 字段表

“缺省”列是字段不写时的取值。类型列与实现里的 `Kind` 一一对应。

<!-- fields:begin -->
| 字段 | 类型 | 缺省 | 含义 |
|---|---|---|---|
| `clock.start_us` | uint | `0` | 宿主单调时钟的起始微秒 |
| `clock.idle_wake_us` | uint | `0` | 空闲且无在途工作时最长睡眠的微秒数；0 表示睡到外部事件唤醒 |
| `kernel.slots` | uint | `16` | 内核 Trigger 槽位数（1–1024） |
| `kernel.receipt_limit` | uint | `1024` | 内核回执缓冲容量；0 表示不记录 |
| `kernel.admission` | object|null | `null` | 模型准入限额；缺省不设准入，纯程序配置下模型请求恒为 0 |
| `kernel.admission.base_rpm` | uint | `60` | 每分钟基础模型请求数（含语音） |
| `kernel.admission.hard_rpm` | uint | `90` | 每分钟硬上限（含语音与临时提额） |
| `kernel.admission.voice_rpm` | uint | `0` | 语音预留 RPM |
| `kernel.admission.concurrency` | uint | `4` | 同时在途的模型轮次上限 |
| `kernel.admission.voice_slots` | uint | `0` | 语音预留并发槽 |
| `device.kind` | string | `"browser"` | 设备启动方式，`browser` 或 `stdio` |
| `device.command` | string[] | `[]` | `stdio` 必填，首项为受信设备可执行文件路径，其余各项为独立参数 |
| `device.node` | string | `"node"` | 运行适配器脚本的 Node.js 可执行文件；裸名称按 PATH 查找，显式相对/绝对路径按配置文件目录解析 |
| `device.adapter` | string | `"browser/adapter.mjs"` | 适配器脚本路径；相对路径以配置文件所在目录为基准 |
| `device.url` | string | `""` | 适配器打开的页面；不带协议时视为本地文件（以配置文件所在目录为基准） |
| `device.headless` | bool | `true` | 无窗口运行浏览器 |
| `device.user_data_dir` | string|null | `null` | 持久化浏览器配置目录，省略或设为 `null` 使用临时目录，拒绝空白值和 NUL |
| `device.channel` | string|null | `null` | 浏览器通道（`chrome`、`msedge` 等），省略或设为 `null` 使用适配器默认值，拒绝空白值和 NUL |
| `device.allow_roots` | string[] | `[]` | 传给支持 file URL 白名单的适配器的允许根目录，按配置文件目录解析，每项拒绝空白值和 NUL |
| `device.allow_origins` | string[] | `[]` | 传给支持 HTTP(S) 来源白名单的适配器的精确 origin，每项拒绝空白值和 NUL |
| `device.viewport` | string|null | `null` | 适配器请求的视口：`native` 或 `WxH`（两边为正整数）；`null` 表示适配器默认 1280x720 |
| `device.device_scale_factor` | number|null | `null` | 设备像素比，指定时须为正的有限数。随附适配器在固定视口下默认使用 1，`native` 下须留为 `null` 并使用浏览器实际值 |
| `device.capture_format` | string | `"jpeg"` | `capture` 请求的图像格式 |
| `device.capture_quality` | uint | `90` | `capture` 请求的 JPEG 质量；浏览器设备要求 0–100，选择 PNG 时也校验此范围 |
| `device.scene_max_age_us` | uint | `0` | 场景观测可用于规划效果的最长微秒数；0 表示总是用最近一次观测 |
| `device.act_ttl_ms` | uint|null | `null` | `act` 请求在适配器里最多等待的毫秒数；缺省由设备决定 |
| `device.max_pending` | uint | `256` | 宿主对设备保持的在途请求上限；超过上限的作业在到达设备前被拒 |
| `device.wake_poll_us` | uint | `500` | 设备泵线程轮询适配器并唤醒宿主的间隔微秒数；泵 active 且宿主在同一时刻重复 step（预卷等待循环）时，宿主也会非阻塞直接 drain 设备并与泵线程串行化，以少等一个间隔（见 `docs/HOST.md` 高帧率收口 r3） |
| `device.idle_poll_us` | uint | `5000` | 没有在途请求时设备泵阻塞等待的微秒数上限；适配器没有到达通知，这个值界定一条主动消息（事件、紧停）最久等多久 |
| `model` | null \| {kind: http\|script, …} | `null` | 模型传输：`null`（纯程序）、`{"kind":"http", …}` 或 `{"kind":"script", …}` |
| `model_routes` | array | `[]` | 附加可信路由，每项含 model 对象及可选的 capabilities，要求供应端与模型组合唯一 |
| `model_routes[].model` | model | `—` | 与 model 相同的脚本或 HTTP 端点配置 |
| `model_routes[].capabilities.text` | bool | `true` | 允许文本输入 |
| `model_routes[].capabilities.image` | bool | `true` | 允许图像输入 |
| `model_routes[].capabilities.video` | bool | `true` | 允许视频帧输入 |
| `model_routes[].capabilities.audio` | bool | `false` | 允许音频输入 |
| `model.kind` | string | `—` | 模型类型：`http` 或 `script` |
| `model.provider` | string | `—` | 供应端名：`deepseek-official`、`opendesign-amr`，或带 `base_url` 的自定义名 |
| `model.base_url` | string|null | `null` | Responses 端点；覆盖预置供应端的端点。必须是 https，回环地址可用 http |
| `model.send_tools` | bool|null | `null` | 是否发送工具定义与选择策略，未指定时沿用供应端预设 |
| `model.model` | string | `—` | 请求里的模型名 |
| `model.key_env` | string|null | `null` | 保存密钥的环境变量名（只写名字）；与 `key_file` 二选一 |
| `model.key_file` | string|null | `null` | 保存密钥的文件路径；与 `key_env` 二选一 |
| `model.effort` | string|null | `null` | 未设置 `inference.effort` 的 Trigger 使用的思考强度 |
| `model.max_output` | uint|null | `null` | 未设置 `inference.max_output` 的 Trigger 使用的输出上限 |
| `model.target_ttfa_ms` | uint|null | `null` | 目标首动作时延（毫秒） |
| `model.path` | string | `—` | 脚本化模型的脚本文件路径（`kind: script`） |
| `archive.path` | string|null | `null` | 上下文归档的 SQLite 文件路径；`null` 表示宿主私有**临时磁盘文件**（`%TEMP%/hyperreact-archive-host-<pid>-<n>-<nonce>.sqlite`，真实 WAL、`synchronous=OFF`，正常退出删除），不是纯内存。显式路径为持久文件，不删除 |
| `archive.mode` | string|null | `null` | 显式归档模式：`ephemeral`（缺省且无 path 时：私有临时文件写盘）、`durable`（需要 `archive.path`，持久文件）。`memory`（纯内存）被常驻宿主**明确拒绝**（配置错误 `archive.mode: memory is not available ...`）：异步 writer 用第二条连接、共享缓存内存无 WAL。`ephemeral`+path、`durable`无 path 也被拒。详见 `docs/ARCHIVE-HOST.md` §13 |
| `programs.call_timeout_ms` | uint | `0` | 程序等待回复的最长毫秒数；0 表示 5 秒 |
| `programs.retry_us` | uint | `0` | 程序队列满时重试入队的间隔微秒数 |
| `programs.trusted` | string[] | `[]` | 进程内可信程序清单：`kernel`、`any_click`、`track_click`；后两个需要 `tools.enabled` |
| `programs.pool_long_workers` | uint | `64` | 进程内程序运行池的常驻线程上限；超过时调用以明确原因失败，0 表示关闭 |
| `programs.managed` | object|null | `null` | 托管（进程外）程序部署 |
| `programs.managed.root` | string | `"target/managed"` | 部署根目录，存放暂存与产物目录 |
| `programs.managed.id_base` | uint | `4294967296` | 托管程序的内核版本号，Trigger 的 `target.program.id` 写它 |
| `programs.managed.roi_inputs` | string[] | `[]` | 按单个显式 ROI 的 latest 窗口接收帧的托管 Trigger ID |
| `programs.managed.relay_grants` | array | `[]` | 托管转委托调用授权，每项为来源和目标 Trigger ID |
| `programs.managed.relay_grants[].from` | string | `—` | 转委托来源 Trigger ID |
| `programs.managed.relay_grants[].to` | string | `—` | 转委托目标 Trigger ID |
| `programs.managed.roi_relay` | bool | `false` | 允许 ROI 回执转委托，需同时启用 roi_protocol |
| `programs.managed.roi_tiles` | bool | `false` | 允许 ROI2 多图块交付，需同时启用 roi_protocol |
| `programs.managed.roi_protocol` | bool | `false` | 启用受信工作进程的 ROI1 只读映射协议 |
| `programs.managed.runtime` | string | `"trusted_low_integrity"` | 运行隔离：`app_container` 或 `trusted_low_integrity` |
| `programs.managed.max_workers` | uint | `1` | 宿主允许独立部署的工作进程数上限 |
| `programs.managed.submissions` | array | `[]` | 每项独立部署一个工作进程，按数组顺序分配程序 ID |
| `programs.managed.submissions[].entries` | array | `—` | 显式入口表，启用 CALL1。省略时沿用旧协议 |
| `programs.managed.submissions[].entries[].name` | string | `—` | 唯一函数名 |
| `programs.managed.submissions[].entries[].rights` | string[] | `—` | 入口权限上限，必须包含 fire 和 run |
| `programs.managed.submissions[].entries[].exclusive` | bool | `false` | 独占整个程序实例 |
| `programs.managed.submissions[].entries[].concurrency` | uint | `0` | 非独占入口并发上限 1 到 4，独占时为 0 |
| `programs.managed.submissions[].source` | string | `—` | 单文件源码路径；相对路径以配置文件所在目录为基准 |
| `programs.managed.submissions[].language` | string | `—` | 源码语言：`rust` 或 `cpp` |
| `programs.managed.submissions[].trust` | string | `—` | 信任级别：只有 `trusted` 可部署，`untrusted` 一律拒绝 |
| `sql_programs` | any | `{"programs":{}}` | 命名只读 SQL Program：`programs.<name>.{query,bindings,nodes}`，供 `sql:<name>` 输入块读取 |
| `preroll.capacity_bytes` | uint | `67108864` | 帧时间轴容量（字节） |
| `preroll.retention_us` | uint | `10000000` | 帧保持可取样的微秒数 |
| `preroll.encode_threads` | uint | `2` | 编码线程数；编码不在宿主线程上运行 |
| `preroll.lead_us` | uint | `50000` | 采集请求比理论时刻提前的微秒数；实际提前量不超过半个帧周期 |
| `capture.change.enabled` | bool | `true` | 启用有效 frame_change Trigger 的本地变化 watcher；关闭时不采样、不派发 |
| `capture.change.voice_query_anchor` | bool | `false` | 可信本地语音 Query 获准启动时，为已有权限的变化监听器请求锚点采样；不传递语音文本 |
| `capture.change.sample_ms` | uint | `50` | watcher 本地采样间隔毫秒（1–10000）；是本地资源预算，不是模型请求频率 |
| `capture.change.timeout_ms` | uint | `500` | watcher 单次在途采集最长等待毫秒（1–60000），超时放弃并记 Stale/Timeout |
| `capture.change.max_watchers` | uint | `16` | 同时活跃的去重 watcher 上限（1–256） |
| `capture.change.max_frame_bytes` | uint | `8388608` | watcher 单帧预算：解码后原始 RGBA 字节 w*h*4 与压缩 wire 字节（adapter JPEG）都必须 <= 此值才解码/缓冲；超限拒绝并发 change.frame_rejected(frame_too_large)，不分配解码输出 |
| `tools.enabled` | bool | `true` | 安装 `any_click` / `track_click` 并绑定它们的信号 Trigger |
| `tools.any_slot` | uint|null | `null` | `any` 工具 Trigger 的槽位；缺省用倒数第二个 |
| `tools.track_slot` | uint|null | `null` | `track` 工具 Trigger 的槽位；缺省用最后一个 |
| `tools.candidates.enabled` | bool | `false` | 生产候选来源：宿主向设备适配器发 `candidates` 请求，校验后原子发布到 `ToolState`；需 `tools.enabled` |
| `tools.candidates.refresh_ms` | uint | `250` | 两次候选刷新请求的最小间隔 |
| `tools.candidates.max_age_ms` | uint | `2000` | 候选快照在预约时的最大年龄；超龄拒绝，不盲点 |
| `tools.candidates.timeout_ms` | uint | `1000` | 单个 `candidates` 请求的有界等待；超时后另发新请求，旧回包视为迟到 |
| `tools.candidates.roi` | object|null | `null` | 候选列出的 CSS ROI `{x,y,width,height}`；null 为整视口 |
| `tools.vision.enabled` | bool | `false` | 需 `tools.enabled`。按候选身份绑定追踪。启用 `browser-host` 的构建采集 JPEG，精简构建采集紧密排列的 `raw` RGBA8。设备均需报告 CSS 视图的 `geometry`，见[追踪采样说明](HOST.md)。 |
| `tools.vision.refresh_ms` | uint | `100` | 视图采集周期 |
| `tools.vision.timeout_ms` | uint | `1000` | 单个视图采集的有界等待 |
| `tools.vision.max_age_ms` | uint | `800` | 视图帧在 track 校验时的最大年龄 |
| `tools.vision.roi` | object|null | `null` | 视图采集 CSS ROI `{x,y,width,height}`；null 为整视口 |
| `tools.vision.tracks` | array | `[]` | 命名追踪绑定：`{name,label,icon_px=21,speed_px_s=1200,max_gap_us=1000000,max_error_px=48}`；`name` 唯一、去空白非空、无控制字符、≤8192 字节，按原样匹配模型 `track` 的 name |
| `tracking.algorithms` | any | 两内置算法 | 宿主发布的可选追踪/预测算法声明列表：`{name,version,kind,enabled}`；默认仅 `last_position@1` 与 `constant_velocity@1` 两内置（builtin） |
| `tracking.algorithms[].name` | string | — | 算法安全标识（ASCII 字母/数字/_/-，首字符字母或 _，≤64）；大小写敏感 |
| `tracking.algorithms[].version` | uint | `1` | 算法版本，正整数；与 name 组合唯一 |
| `tracking.algorithms[].kind` | string | `"builtin"` | 算法来源：`builtin`（仅 last_position/constant_velocity@1，保留内置 id 不可声明为 trusted_rust）或 `trusted_rust`（工厂只能由宿主 Rust `Host::register_tracking_algorithm` 注册，JSON 不含代码/源码） |
| `tracking.algorithms[].enabled` | bool | `true` | 该算法版本是否启用；禁用/删除后新调用拒绝，旧绑定在提交前复核失败零动作 |
| `tracking.default.name` | string | `"last_position"` | 未指定算法时新建绑定使用默认算法名；必须指向已声明且 enabled 的算法 |
| `tracking.default.version` | uint | `1` | 默认算法的版本；必须与默认 name 一起精确指向已声明且 enabled 的条目 |
| `symbols` | array | `[]` | 静态符号目录；每项安装为一个 Symbols 协议可用符号，由 Trigger 的 input.tools.tail 选择 |
| `symbols[].name` | string | `—` | 符号在工具目录里的名字 |
| `symbols[].code` | string | `—` | 单个 ASCII 字母或数字，供 Symbols 输出绑定 |
| `symbols[].label` | string | `""` | 菜单里显示的动作说明 |
| `symbols[].action` | any | `—` | 内核动作对象，例如 `{"click":{"x":1,"y":2}}`；必须可由宿主符号执行路径表达（`drag`/`button_up` 等无宿主效果映射的动作在语义校验与注册时拒绝） |
| `triggers` | array | `[]` | 初始 Trigger 列表；每一项是契约 `TriggerConfig` 加上宿主字段 |
| `triggers[].slot` | uint|null | `null` | 内核槽位；缺省取最小的空闲槽位 |
| `triggers[].ring` | string|null | `null` | 管理上限 Ring：`system`、`supervisor`、`reactor`；缺省取 `identity.ring` |
| `triggers[].rights` | string[] | `null` | 内核权限位名列表。省略时授予 `fire`、`renew`、`commit`，程序或宏目标加 `run`，frame_change 来源加 `view` 和 `capture` |
| `triggers[].owner` | string|null | `null` | 创建者；缺省取 `identity.owner` |
| `triggers[].anchor` | string|null | `null` | 上下文锚点：`base`、`self` 或本配置登记的 `T<n>`；缺省取 `context.anchor` |
| `triggers[].management` | bool | `false` | 显式为 Ring 1 模型 Trigger 打开完整 `tg` 管理语法；仅 `ring=supervisor`、`target.kind=llm`、`inference.protocol=functions` 且 `input.tools.core=true` 时有效；不授予任何权限 |
| `triggers[].execution` | string | `"normal"` | 执行档：`normal` 为普通按授权执行；`macro_only` 为可选纯宏档，仅 Ring 2 Symbols Trigger 可用，要求 `output.macros` 非空、`output.free_text=false`、`input.tools.core=false`、无 tail/工具块，只暴露 Ring 1 绑定且版本钉死的获授权宏；`macro_selector` 为 Ring 2 Functions 选择器档，同一 fail-closed 限制但只露单个 `run {"op":"<id>@<version>"}` 工具，枚举每轮从 `output.macros` 与 live use grant 刷新 |
| `triggers[].clearance` | uint | `0` | 宿主专用上下文归档清除级别 0–255；与 content_classes 为 AND：节点 clearance 不得高于调用者，且类别位必须全部在调用者允许集合内。模型 tg get 不可见，不可编辑 |
| `triggers[].content_classes` | string[] | `[]` | 宿主专用内容类别凭证：`security`、`privacy`、`health` 的任意子集；缺省 []（无类别凭证，任何带标签节点均不可读）。与 clearance 同时满足才可读；只影响后续读取/锚点/SQL/编辑，模型 tg get 不可见且不可修改 |
| `triggers[].root_grants` | array | `[]` | 宿主根授权：Trigger 登记后由宿主发出 |
| `triggers[].root_grants[].holder` | string | `—` | 持有者：`self` 或本配置登记的 `T<n>` |
| `triggers[].root_grants[].target` | string | `—` | 目标：`self` 或本配置登记的 `T<n>` |
| `triggers[].root_grants[].right` | string | `—` | 契约权限名，如 `read`、`write:source.period_ms`、`text`、`fire`、`get`、`pause` |
| `triggers[].root_grants[].level` | string | `"use"` | 级别：`use`、`manage`、`manage_manage` |
| `obs.bus_capacity` | uint | `4096` | 事件总线环形缓冲容量 |
| `obs.dir` | string|null | `null` | JSONL 落盘目录；缺省只在内存里保留事件 |
| `obs.file` | string | `"events.jsonl"` | `obs.dir` 里的文件名 |
| `obs.jsonl` | string|null | `null` | JSONL 落盘文件的完整路径；与 `obs.dir` 二选一 |
| `obs.rotate_bytes` | uint | `8388608` | 单个 JSONL 文件的大小上限，超过即轮转 |
| `obs.max_backups` | uint | `4` | 轮转后保留的备份文件数 |
| `obs.latency_samples` | uint | `64` | 每个时延分桶保留的样本数 |
| `audit.query_enabled` | bool | `false` | 显式启用只读溯源工具 `trace` 和有界内存审计索引；默认关闭且不保留审计记录 |
| `audit.capacity` | uint | `4096` | `trace` 审计索引保留的事件数上限（1–65536）；满时淘汰最旧记录并计入 `audit.dropped` |
| `audit.journal.path` | null\|string | `null` | （可选）本地 append-only 已脱敏审计 journal 路径；null/省略关闭且零文件；不轮转不改写，启动 fail-closed 校验整条哈希链；同一路径仅允许一个活动 writer（旁车 `<path>.lock` 独占锁，第二写者拒绝启动） |
| `audit.journal.max_bytes` | uint | `8388608` | journal 文件硬上限（1024–67108864 字节）；1024 容量的有界异步队列满或下一条越界时丢弃并计 `dropped_capacity`，`stats()` 的 flush fence 等待调用前已入队记录由 writer 处理，已有字节不变 |
| `audit.journal.fsync_each_record` | bool | `false` | true=每条完整记录后 sync_data；false=仅 OS 缓存。均不保证 exactly-once/硬件断电持久；慢盘不阻塞同步 emit，写入错误使 journal fail-stop，崩溃可能丢失队列尾 |
| `checkpoint.mode` | string | `"off"` | 动态状态持久 checkpoint：`off`（默认，零 I/O）或 `durable`（原子临时文件+fsync+rename）；仅宿主配置，模型不可编辑 |
| `checkpoint.path` | string|null | `null` | `durable` 时必填；checkpoint JSON 路径，必须不同于 `archive.path`，且需要 durable archive（同一持久运行上下文） |
| `checkpoint.fsync` | string | `"FULL"` | 首版仅接受 `FULL`：临时文件 `sync_all` 后原子替换；失败保留上一好版本并 fail-stop |
| `recovery.on_restart` | string | `"pause"` | 重启策略；首版仅实现 `pause`：恢复后动态 Trigger 默认暂停，等待 `Host::resume_recovered`。`resume_rebased` 未实现且被配置校验拒绝 |
| `panel.port` | uint | `17391` | 面板的回环端口；0 表示禁用面板 |
| `panel.addr` | string | `"127.0.0.1"` | 面板绑定的回环地址 |
| `security.policy` | any | `最小授权` | 安全引擎策略 `security::Policy`，见 `docs/SECURITY.md` |
| `budget.model` | any | `null` | 模型上限 `budget::ModelLimits`；缺省取所配模型的预置值 |
| `budget.max_images` | uint|null | `null` | 一轮最多发送的图像张数（跨 Feed）；缺省不设上限 |
| `budget.max_bytes` | uint|null | `null` | 一轮最多发送的图像字节数（跨 Feed）；缺省不设上限 |
| `budget.max_tokens` | uint|null | `null` | 一轮最多消耗的视觉 token（跨 Feed）；缺省不设上限 |
| `notices` | any | 默认阈值 | 宿主策略：模型可见易失提示的临期阈值（非 Trigger 配置，模型不可编辑，也不授予额外轮数/寿命） |
| `notices.aging_fire_remaining` | uint | 3 | 周期 Trigger 剩余轮数不超过此值时附带 [TG_AGING] 提示 |
| `notices.aging_fire_used_pct` | uint | 75 | 周期 Trigger 已用比例达到此百分比时附带 [TG_AGING] 提示 |
| `notices.aging_ttl_ms` | uint | 3000 | 周期 Trigger 剩余有效寿命不超过此毫秒值时附带 [TG_AGING] 提示 |
| `voice` | any | 默认关闭 | 宿主本地可信语音控制面配置（非 Trigger 配置，模型不可编辑）；不改变 admission.voice_* 预留语义 |
| `voice.enabled` | bool | `false` | 是否启用可信本地 voice 控制面；关闭时 Query/Redirect/Stop 均被拒绝且无效果、无事件 |
| `voice.channel` | string | `"voice"` | 保留给语音 Query transcript 的外部通道名；必须与唯一 rpm_class=voice 模型 Trigger 的 source.external.channel 一致（或后者为 */空通配） |
| `voice.max_pending` | uint | `8` | 尚未准入的 Query/partial utterance 有界等待队列长度（1..=1024）；满了明确拒绝新 utterance |
| `voice.max_utterance_bytes` | uint | `8192` | 送入模型请求的 transcript 原始字节上限（1..=1048576）；超长按 UTF-8 字符边界确定性截断并说明 original_bytes/truncated |
<!-- fields:end -->

`security.policy` 与 `budget.model` 的内部字段由各自模块定义（`security::Policy`、`budget::ModelLimits`），未知字段同样被拒绝。

`voice` 是默认关闭的可信本地语音控制面宿主策略（非 Trigger 字段、模型不可编辑），只使用独立预留的 voice lane，不改变 `kernel.admission.voice_*` 的含义。API、Stop/Redirect 语义、信任边界与未接入真实 ASR 的范围说明见 [VOICE.md](VOICE.md)。

### 2.1 追踪算法 `tracking`

`tracking` 是 P04 新增的宿主发布算法注册表配置（已有配置缺省即两内置算法，见字段表）。JSON 只声明 metadata：`kind=builtin` 仅允许 `last_position@1`/`constant_velocity@1`，其他名字（以及同名更高版本，如 `last_position@2`）必须 `kind=trusted_rust` 且由宿主 Rust 调 `Host::register_tracking_algorithm(name,version,factory)` 附上可信 `Predictor` 工厂；声明本身不代表可用（未注册时 `available=false`，动态 schema 不列、调用 `algorithm_unavailable`）。配置形状检查 `deny_unknown_fields`：`source`/`code`/`factory` 等注入字段被拒绝。`(name,version)` 必须唯一、`version>0`、`name` 安全标识；`default.name/version` 必须指向已声明且 enabled 的条目。运行时 `set_tracking_algorithm_enabled`/`remove_tracking_algorithm` 会撤销旧绑定的 live token（新调用拒绝，旧引用提交前复核失败零动作）；重新启用 mint 新 token，不会复活旧引用。模型 `track` 的 `algorithm` enum 每轮按当前 enabled/已注册/调用者 `VIEW|HID|RUN` 动态刷新。保留内置 id `last_position@1`/`constant_velocity@1` 的 `trusted_rust` 声明被配置校验拒绝，`register_tracking_algorithm` 对内置 id 返回 `BuiltinConflict`；同名更高版本可作为 trusted_rust 声明/注册，但旧数字 `{"id":n,"method":m}` 由 intents 固定 pin 内置 `m@1`。`track.algorithm.selected` 仅在 `program_track_click` 成功启动流后发出，失败仅 rejected。完整模型契约、版本 pin、模板惰性绑定和限制见 `docs/TRACKING.md`。

### 2.2 托管程序

`programs.managed` 部署一个或多个进程外程序（`docs/MANAGED.md`）：

- `root`、`submissions[].source` 的相对路径以配置文件所在目录为基准。
- `submissions` 至少一项，数量不得超过 max_workers（默认 1）。第 i 项从零开始编号，程序 ID 为 id_base + i。每项独立编译、启动和回收，独占约束只针对同一程序。提高上限会增加同时编译和运行的资源占用。`trust` 只能是 `trusted`；`untrusted` 一律拒绝，因为编译器没有沙箱。`language` 是 `rust` 或 `cpp`，源码必须是单文件、无依赖声明。
- 例如两个进程分别绑定配置中的 T1、T2。设置 `"max_workers":2,"roi_protocol":true,"roi_relay":true,"roi_inputs":["T1"],"relay_grants":[{"from":"T1","to":"T2"}]`。这里的编号按配置顺序解析，异步编译完成顺序不影响目的地。宿主在双方注册后授予一次函数调用权。之后撤权不会因第三个程序注册而自动恢复。
- T1 需有 VIEW、SIGNAL 和 DELEGATE_FRAME，且仅配置一个带显式 ROI 和 latest 窗口的 feed。预卷应发布原始帧，或发布与该区域完全一致的 1:1 JPEG。出队时取同场景且满足 max_age_ms 的最新一帧，缺帧、过期或无法完整裁出授权区域时取消该轮。已有上游帧时沿用上游授权。T2 使用名称为 `*` 的 signal 源，可不授予 VIEW。工作进程在 ROI 回执中写入 `FWD1 {"to":"T2","roi":[2,2,1,1],"args":42}` 即可请求转交一个像素。未列入 relay_grants 的 CLI 路线默认拒绝。
- 每项可用 `entries` 声明完整入口表并启用 [CALL1 协议](MANAGED.md#具名入口与并发回复)。具名入口按表中权限上限、并发数或整实例独占约束运行。配置权限不能超过入口上限，转委托需要另行授权。
- 提交后编译、哈希、启动与握手在部署器自己的线程上进行，宿主循环照常运行。版本就绪后宿主把它切入内核。未配置 entries 时，宿主按等待中的 Trigger 所写的 `target.program.function`（以及它们的 `input.blocks[].source` 里引用的 `program:<id>.<name>`）声明具名入口，再登记这些 Trigger。
- 多个 Trigger 可以共享同一个托管程序：每个 Trigger 按自己的 `target.policy`（`ordered`、`parallel`、`latest` 或 `exclusive`）在内核队列里排队，由宿主用每次调用自己的事件引用精确对应回它的轮次。`latest` 只替换同一来源尚在排队的同类调用，已派发调用继续执行。普通轮和 Grace 分开处理。回退到不支持托管 latest 的版本前将其改为 ordered。`target.exclusive_instance` 需要一个独占的操作系统 Job，因此声明它的托管 Trigger 必须独占该程序：同一托管程序绑定多个 Trigger 时配置在部署前拒绝这个组合。
- 托管调用的宿主侧轮次期限取 `programs.call_timeout_ms`（0 时保留缺省的 30 秒）；部署器看门狗在配置了正数时取其加 1 秒，作为宿主未按期限取消时的兜底，0 时保留部署器默认的 5 秒。超期的调用由宿主取消（`round.aborted{reason:"deadline"}`，报告 `CallIsolated{reason:Cancelled}`）；隔离后仍不回复的挂死宽限保持默认 5 秒。独占实例被撤 RUN 后宿主持续泵部署器直到操作系统退出确认（`program.finished` 报告 `Terminated { exit_code: Some(..) }`），不会因轮次已经结束而停止观察。
- 指向托管程序的 Trigger 在版本就绪之前不登记；就绪之前宿主就退出（例如 `--self-test` 到时）按运行期失败处理，退出码 1。部署失败（编译、启动、产物复核）同样处理。
- 托管轮次的 `Turn` 从出队起归部署器所有。宿主每步只泵一次部署器，在部署器报告该调用完成、被隔离、被丢弃或丢失时结束对应的轮次（`round.finished` / `round.aborted`）。超过 `programs.call_timeout_ms`（缺省 30 秒）的调用由宿主取消（`round.aborted{reason:"deadline"}`）。优雅停止先等在途轮次在排空预算内全部终结（完成或被取消），超时才算未排空。

### 同时使用多个模型

保留默认的 `model`，将附加路由写入顶层 `model_routes`。例如以下配置片段增加一个仅接收文本的脚本模型。

```json
{
  "model_routes": [{
    "model": {"kind":"script", "path":"fast.json", "provider":"local", "model":"fast"},
    "capabilities": {"image":false, "video":false}
  }]
}
```

Trigger 在 `inference` 中指定 `provider` 和 `model`，缺失的分量取自主模型。组合必须唯一且已注册，匹配失败不会改投其他账号。附加 HTTP 路由沿用主模型的配置格式及密钥规则，可共用环境变量。每个路由独立声明输入能力，声明不改变供应端的实际协议。主模型沿用默认能力。

只登记可接收相同上下文的可信端点。授予切换模型的权限前，检查历史消息、预卷和工具结果是否允许发往所有可选端点。Trigger 不能自行增加端点或指定密钥来源。

## 3. Trigger 条目

`triggers[]` 的每一项是一棵契约 `TriggerConfig`（`identity`、`source`、`schedule`、`limits`、`target`、`inference`、`context`、`input`、`capture`、`view`、`output`、`validity`、`lifecycle`）加上宿主字段。契约字段的规则由 `contract::validate_at` 校验，全部违规逐条列出。

**热编辑与到期。** `limits` 的 hot 编辑只改寿命/轮数边界，不决定定时槽位。通过 `tg set` 把 `limits.expires_at_us` 单独缩短到仍晚于当前 `now`、但早于已排定的下一次 `due` 是合法的 hot 编辑：版本递增后立即生效，实例在到期时刻转为 `expired`，该 `due` 不发射；无需也不重排定时相位。若同一增量改动 `source` / `schedule` 使新的或已排定的定时槽位落在新的到期时刻或之后，仍拒绝 `NeverFires`；到期时刻不晚于 `now` 仍由 `validate_at` 拒绝。`limits.max_fires` 等其它 `limits` 叶子的 hot 编辑也不重排定时；`re_admit` 字段仍按字段表重新准入。写入仍需要对应 `write` 权限，预算影响与重新准入规则、版本并发条件均照旧执行。详见 `docs/CONTRACT.md` 第 4 节。

`view` 节默认 `enabled:false`；只有显式写 `"view": {"enabled": true, ...}` 且该 Trigger 的 `rights` 含 `view`、`input.tools.core` 为 true、协议为 `functions` 时，模型才在核心工具菜单看到 `view`。完整字段、预设、校验边界与 G-20 安全阀见 `docs/ACTIVE-VISION.md`；字段表由 `docs/CONTRACT.md` 的 7 个 `view.*` 叶子给出。例如：

```json
"view": {"enabled": true, "modes": ["wide", "roi", "flow", "burst_grid"], "max_fps": 15, "max_window_ms": 1000, "max_ttl_ms": 3000, "max_ttl_turns": 2, "max_pure_rounds": 2}
```

| 宿主字段 | 作用 |
|---|---|
| `slot` | 内核槽位（从 0 起）。缺省取最小的空闲槽位。工具 Trigger 占用最后两个槽位（`tools.any_slot` / `tools.track_slot`）。 |
| `ring` | 管理上限：`system`、`supervisor`、`reactor`。缺省取 `identity.ring`（`reactor`）。 |
| `rights` | 可列出 `fire`、`hid`、`tts`、`hud`、`virtual`、`commit`、`revoke`、`renew`、`condition`、`message`、`frequency`、`capture`、`view`、`inference`、`signal`、`run`、`delegate_frame`。省略时授予 `fire`、`renew`、`commit`，程序或宏目标加 `run`，frame_change 来源加 `view` 和 `capture`。显式列表不会补齐采集权限。必须含 `fire`，程序目标还须含 `run` 和入口要求的位（例如 `capture` 需要 `view`）。 |
| `owner` | 创建者。缺省取 `identity.owner`（空串表示宿主）。 |
| `anchor` | 上下文锚点：`base`、`self`，或本配置登记的 `T<n>`。缺省取 `context.anchor`。`C<id>` 与 `node:<id>` 在本宿主里无法解析，报错。 |
| `root_grants` | 宿主根授权，Trigger 全部登记后由宿主发出。 |

**编号。** 槽位 `s` 上的 Trigger 得到编号 `T<s+1>`（首代）。`root_grants[].holder` / `target` 写 `self` 或本配置登记的 `T<n>`；指向别的编号会在校验时报错。

**运行中修改预算。** 宿主在下一次事件投递、定时调度或语音查询使用额度前，按配置实际生效的顺序更新 `limits.budget`。与暂停或恢复一起提交的预算也遵循此规则。排空期间，`tg set` 的成功回执表示已受理，旧轮结束并安装配置后才更新额度。撤回 `burst` 再授予时，期限从重新授予生效时算起，即使宿主在同一步处理两次变更。仅改提额数量保留原期限，仅改 `burst_ttl_ms` 仍从原授予时间计算。

同一轮里的 `signal` 和 `call` 也遵循生效顺序。例如，普通额度已用尽时，模型先用 `tg set` 撤回接收方的临时提额，再发信号。若变更已生效，接收方不会启动额外的模型轮。即使两条命令在同一个 `wait` 结束后一起执行，结果也相同。程序和宏发起的子调用同样在申请额度时检查已生效的配置。

**Ring 1 完整管理语法。** `triggers[].management: true` 是宿主策略开关，不是权限。缺省 `false`：Ring 1 只暴露默认子集 `+ Tn+ list get set pause resume renew stop`。显式打开后，同一 Trigger 的后续轮次才拿到完整 `tg` 语法（`new`、`copy`、`grant`、`revoke`、`extend`、`reincarnate`、`delete`、`perms` 等）；每条命令仍逐项检查 `root_grants` / 契约授权、Ring 方向与目标状态，缺少授权时只得到拒绝。Ring 0 无需也不能用此开关（本来就完整），Ring 2 永远只接受 `+` / `Tn+`。对非 `supervisor` Ring、非 LLM 目标、非 `functions` 协议或关闭 `input.tools.core` 的条目写 `true` 是配置错误，不会被静默忽略。该开关锁定在宿主配方中；`tg copy`、`tg reincarnate` 与锚定 `tg new` 从来源配方继承 `management` 并在新实例安装后重放（来源为 Supervisor 且新实例仍为 Supervisor 模型时继续完整语法），不再静默退回默认子集。

**Ring 2 普通档与可选纯宏档。** 默认 `execution=normal` 保留按 Ring/协议/实际授权的普通执行：Ring 2 可在 `symbols`/`compact` 中以当轮字符或短命令直接执行被授权的动作与宏，不需要工具选择轮；在 `functions` 下按 Ring 2 的菜单只续订 `tg`、不出现 `define`。可选 `execution=macro_only` 是严格纯宏档，目前仅支持 `ring=reactor`、`target.kind=llm`、`inference.protocol=symbols`，并要求 `input.tools.core=false`、`input.tools.tail=[]`、没有启用的 `tools` 类型输入块、`output.free_text=false`、`output.macros` 为非空允许清单。该档的请求不带任何函数工具目录或 `tg`，配方只保留 Ring 1 通过 `define` 绑定到该 Trigger 的宏字符；字符指向的宏版本、授权和允许清单在发布、授权、绑定与调用前检查，每轮组装前按当前绑定与存活授权刷新，缺失或撤销后不再出现；锁定 `macro_only` 配方上的空 `output.macros=[]` 表示无任何宏可执行（fail-closed），不会退回普通档的「空清单不限制」。`tg copy`/`tg reincarnate` 派生出的新实例继承该锁定策略，并立即剥除任何被授权 `set` 注入的静态工具面；`set` 中写入 `inference.protocol` 因 `immutable` 整条拒绝；无法承载策略的派生形状在修改前拒绝。模型若输出普通动作字符或自由文本，Symbols 解析器没有绑定就会拒绝，不会产生设备动作；宏步骤仍按调用者实际内核位与宏声明权限的交集执行，因此配置仍须显式给 Ring 2 所需的 `hid`/`tts` 等位用于宏步骤，但该档不把这些位暴露成通用工具、符号或直接动作。需要严格纯宏保证时应显式声明 `execution: "macro_only"`。另有显式 `execution: "macro_selector"`：仅 `ring=reactor`、`target.kind=llm`、`inference.protocol=functions`，同样要求 `input.tools.core=false`、`input.tools.tail=[]`、无启用的 `tools` 输入块、`output.free_text=false`、`output.macros` 非空；请求只暴露一个 `run` 工具，其 `op` 枚举为当前允许清单中持有 live use grant（最新未退役且未撤销批准）版本的 `id@version`，每轮组装前刷新、没有 `tg` 或其他工具；伪造 op、未授权版本或允许清单外宏由宿主以 `intent.refused` 拒绝，撤销 grant 后在途快照调用也会被 live grant 复查拒绝。selector 轮的 Host 意图入口还有严格白名单：只接受 `run` 产出的 `Macro`（再经 op/版本/权限核对）及协议自身的无 `call_id` 结束标记；其他任何工具名（含直接动作、tg/signal、`edit`/`sql`、view/trace、define 等）即使被模型直接伪造且权限/归档已授权，也在处理器前显式 `intent.refused` 并回错误工具回执、零设备/归档/宏效果，不再静默 noop。原 `macro_only` Symbols 档语义不变；该白名单与普通档无关。

**带参数宏在低延迟协议上的规则。** `functions` 的 `macro` 工具按 `args` 顺序绑定到宏声明的参数，缺少必需参数、参数类型不符或多余参数会在执行前被拒绝。`symbols` 单字符与 `compact` 的 `A <id>` 调用不携带参数：绑定带必需参数的宏到 Symbols 字符会在发布/授权前被明确拒绝；调用带必需参数的宏会因缺参被明确拒绝且不启动调用。带默认值的可选参数按默认值执行是合法空参调用；需要传参的宏应走 `functions` 的 `macro` 工具。

**根授权。** 每条是 `{holder, target, right, level}`。`right` 是契约权限名：动词（`read`、`write`、`fire`、`renew`、`pause`、`resume`、`stop`、`delete`、`copy`、`new`、`reincarnate`、`hid`、`tts`、`hud`、`virtual`、`commit`、`revoke`、`signal`、`run`、`view`、`delegate_frame`）、带字段前缀的 `read` / `write`（`write:source.period_ms`）、八个简写（`text`、`ms`、`effort`、`capture`、`tools`、`tg`、`ctx`、`fresh`），以及 `get`（读整个目标）与 `pause`（暂停与恢复）。`level` 是 `use`（缺省）、`manage`、`manage_manage`。持有者的 Ring 必须能管理目标的 Ring（Ring 0 管全部，Ring 1 管 Ring 1 与 Ring 2，Ring 2 只管 Ring 2）；校验时检查，不满足就是配置错误。

**引用完整性。** 校验会检查：`target.program.id` 是不是本宿主安装的程序（Kernel Program、已启用的工具程序、托管提交）；`target.program.function` 是否是该程序导出的入口（Kernel Program 的内置入口名、工具程序的 `click`）；`input.blocks[].source` 里 `program:<id>.<name>` 引用的程序与函数是否存在；`sql:<name>` 是否在 `sql_programs.programs` 中定义且 Program 合法（名字为 ASCII 标识符、查询 1–8192 字节、绑定至多 64 个、节点范围 1–4096 个）；模型目标的 `inference.model` / `inference.provider` 是否就是所配模型，思考强度是否在供应端允许的列表里；锚点是否指向本配置登记的 Trigger。

**并发与依赖轮（`schedule.max_inflight` / `context.follow` / `schedule.missed`）。** `schedule.max_inflight` 仍是同一 Trigger 的在途上限；省略时周期模型 Trigger 默认 4，其余默认 1。`context.follow=true`（默认）的周期模型 Trigger 是依赖链：同一 Trigger 只允许一个 leader，在它提交或终止前不得从同一未提交 base 再起普通轮；被 follow 依赖或自身上限挡住的到期 tick 按 `schedule.missed` 记账——`skip` 记 `trigger.tick` outcome=skipped（reason=follow_dependency/inflight_cap）并推进，不产生轮次；`coalesce` 保留至多一个最新 trailing pending，旧 tick 记 coalesced 并带 `merged_into`，依赖解除后以最新 tick 的 opportunity 立即起一轮；`catch_up` 按原始 due 入有界 `owed`（`min(max_catch_up, left, 全内核剩余债务预算)`），每 pass 最多起一个 owed/trailing，仍受全局准入与 max_inflight 约束，过期证据不能被续命。`Kernel::tick_ledger(h)` 与 `trigger.tick` 让每个 opportunity 落入 fired/skipped/coalesced/owed/pending 之一，不能把 skipped/coalesced 当 fired。热改 `source`（`period_ms`/`jitter_ms`/`first_ms`/`kind` 等）触发 rearm 时只按新 source 重排 phase（`base`/`tick`/`matched`/`cooldown`/`spent`）并保留单调 `last` 守卫；累计 `opportunities`/`fires`/`ticks_skipped`/`ticks_coalesced`/`ticks_admission_refused` 及事件账本累计 `offered`/`admitted`/`merged`/`dropped` 跨 rearm 保留、不归零。旧运行时尚未结算的 `owed`/`owed_due`、`pending_due`、`trailing_due` 在 rearm 前统一按新策略结算，不会带入新周期或静默丢失：`skip`/`catch_up`（以及新 source 不是 periodic、已无周期窗口时）记入 `ticks_skipped` 并发 outcome=skipped、reason=config_changed 的 `trigger.tick`；只有新策略为 `missed=coalesce` 且新 source 仍为 periodic 时记入 `ticks_coalesced` 并发 outcome=coalesced、reason=config_changed 的收据（`merged_into` 指向新 source 的首个 due）。每次 rearm 结算仍受 128 条 `trigger.tick` 观测上限约束，账本/恢复计数保持精确；`missed` 策略热改而 source 不变时沿用原策略结算。

**CatchUp 债务与 `trigger.tick` 观测边界。** `schedule.max_catch_up` 的合法范围是 `1..=65536`（仅 `missed=catch_up`；其他策略必须为 `null`），与 checkpoint 恢复格式的单槽 `owed_due` 上限一致；创建、注册与 hot edit 均经契约校验，超过 65536 以 `schedule.max_catch_up.ceiling` 拒绝。运行时另按全内核已配置槽位的 `owed/owed_due` 合计做准入预算，跨槽总债务不超过 `1,000,000`（与恢复格式全快照合计上限一致），单槽仍受 65536 与剩余 `max_fires` 约束；超出预算的 missed 机会计入 `ticks_skipped`，`Kernel::tick_ledger(h)` 计数保持精确，债务条目与账本不因观测截断而丢失。每次 settlement（fresh Coalesce 吸收旧 trailing、after_fire、blocked 的 skip/coalesce/catch_up、missed 策略热改与 source 变更 rearm 的旧 pending 结算、每个终态槽的终态结算）最多输出 128 条 `trigger.tick` 观测，取按原始 due 顺序的确定性前缀；fresh Coalesce 吸收旧 trailing 时先发出的 1 条 coalesced 计入同一个 128 预算（余下最多 127 条）。未出现在 `trigger.tick` 中的机会仍准确记入账本/债务，消费者应以 `Kernel::tick_ledger(h)` 与恢复后的 owed 为准，不能把观测前缀当作逐条事件计数。实例进入终态（`expired`/`exhausted`/`revoked`）或停止发射（fire-only stop、自然结束）时，该槽无法再偿还的 CatchUp 债务在终态转换处一次性结算：`owed` 清零、`owed_due` 清空，`max(owed, owed_due.len())` 计入 `ticks_skipped`（内存态计数不一致时防御性取较大值；restore 本身拒绝非空 `owed_due` 长度不等于 `owed` 的快照，并把空的 legacy 列表按 `owed` 展开），并按原始 due 顺序最多发出 128 条 `outcome=skipped` 的 `trigger.tick` 收据，`reason` 使用既有终止原因 `expired`/`exhausted`/`revoked`/`stopped`；重复 `end`、已 Draining 的终态槽、无债务槽与非 CatchUp 槽不重复记账或补发事件。该结算释放跨槽 1,000,000 预算，并使终态槽导出快照的 `owed/owed_due` 为 0。升级前已保存的旧快照中，终态/自然停止/fire-only stopped 槽若带 `owed`/`owed_due`，restore 按原样保留，不静默改写历史；这些死债在槽复用或删除前仍占跨槽预算（新存活 CatchUp 槽的 room 相应减少），升级后的新终态结算只阻止新增死债。旧快照若配置 `max_catch_up > 65536`，恢复时按 `schedule.max_catch_up.ceiling` fail-closed 拒绝；65536 与 1,000,000 上限、恢复格式及其上限本身均未改变。

`context.follow=false` 是显式 sibling 并发路径：同锚点、无 edit 的多轮可都提交为 siblings，mapped head 移到最后提交者（适合独立采样的高帧率 Trigger，配合 `max_inflight>=4`）；若 edit/恢复/外部分支改变了祖先关系，仍按 archive commit conflict fail-closed。follow=true 的旧式“并发猜、输者 stale-abort”不再是默认：精确当前 head 的 commit 检查仍在，但用于非周期事件重叠、编辑屏障或意外外部分支，正常周期依赖由 leader 串行化避免。`inference.target_ttfa_ms` 是软目标，不改变上述准入/上限/validity；完整边界见 `docs/ARCHIVE-HOST.md` §7 与 `docs/HOST-LLM.md`。

**直接宏目标。** `target.kind="macro"` 与 `target.macro:{"id":<正整数>,"version":<null|正整数>}` 是正式可用的宿主配置，不要求同时配置 `model`（`model:null` 时直接宏仍运行；宏内 model 步骤仍需要模型传输）。宏注册表是动态宿主状态：配置登记时只校验目标形状、权限和生命周期，不要求 id 已发布；未发布、错版本、退役、无 live `use` grant、批准撤销、缺必填参数都在调度启动时明确拒绝并产生 `macro.refused`/`round.aborted`，不会静默降级或换版本。`id` 按规范十进制字符串映射到 `MacroDef.id`（例如 `7` → `"7"`；legacy 自动 id 如 `T2.A` 不能直接目标寻址）；`version:null` 取启动时最新未退役版本，显式版本固定，最新版撤权/撤销批准时不回退到旧版。显式 `rights` 必须包含 `run`；缺省非 LLM 权限自动加 `run`。宏步骤还按既有权限交集检查调用者的当前内核位（click 需 `hid`，model 需 `inference`，program 需 `run`+`signal`，signal 需 `signal` 及对目标的路由授权等）和版本钉死的 `use` grant（通常由 Ring 1 的 `define.grant` 授予，例如 `["T2"]`）；直接目标没有参数载体，调用时传空对象，必填参数会被拒绝、可选项用默认值。详细设计、事件、lifecycle 与 Grace 行为见 `docs/MACROS.md` 第 12 节。

## 4. 密钥约定

- 配置只写**密钥来源**：`model.key_env`（环境变量名）或 `model.key_file`（密钥文件路径），二选一，都不写或都写都是配置错误。`key_env` 不能是 `PATH`、`SystemRoot`、`TEMP`、`NODE_OPTIONS` 等系统变量（大小写不敏感）：宿主会删除它点名的变量，系统变量被删会让子进程起不来。
- 密钥值只在进程启动时读一次：环境变量取其值，密钥文件读全文后去掉首尾空白。读不到（变量未设置、文件不存在、文件为空）按配置错误退出，错误信息只出现变量名或文件路径。
- 密钥来自环境变量时，宿主在创建任何线程和子进程之前把这个变量从自己的环境里删除，所以设备适配器、浏览器、托管工作进程和编译器都拿不到它。
- 密钥值不写进日志、JSONL、面板响应、命令行，也不写进任何错误信息；传输层的错误文本会把它替换成 `[redacted]`。
- 不要把密钥写进配置文件本身。配置文件会被面板的原始视图（`raw=1`）与 JSONL 原样记录路径，但不含密钥。

## 5. 脚本化模型

`"model": {"kind": "script", "path": "..."}` 指向一个 JSON 文件，不打开任何网络连接，供离线演示与自测使用：

```json
{
  "repeat": true,
  "scripts": [
    [
      {"type": "text", "text": "I will click the button."},
      {"type": "function_args_done", "call_id": "call-1", "name": "click", "arguments": "{\"x\":120,\"y\":80}"},
      {"type": "completed"}
    ]
  ]
}
```

`repeat: false` 时每个脚本对应一次请求、按顺序播放，脚本用尽后的请求失败（`scripted transport has no script left`）；`repeat: true` 时唯一的脚本用于每次请求（因此 `scripts` 恰好包含一个脚本）。每个脚本必须以终止事件结束。下面及 §6.1 的示例使用 `repeat: true`，让固定 8 秒的 `--self-test` 能完成多轮。步骤类型：

| `type` | 字段 | 含义 |
|---|---|---|
| `text` | `text` | 文本增量 |
| `reasoning` | `text` | 思考增量 |
| `item_added` / `item_done` | `item` | 原始 Responses 项 |
| `function_args_delta` | `call_id`、`delta` | 工具参数增量 |
| `function_args_done` | `call_id`、`name`、`arguments` | 工具调用完成（`arguments` 是 JSON 字符串） |
| `completed` | `usage`（可选） | 正常结束 |
| `failed` | `error` | 失败结束 |
| `other` | `event`、`data` | 未知事件 |
| `wait` | `ms` | 等待 |
| `block` | — | 阻塞到请求被取消 |

## 6. 完整示例

### 6.1 本地合成页 + 脚本化模型

先在仓库根目录创建 `scripts/` 并把下面这份**完整**脚本保存为 `scripts/model-script.json`（它和 §5 的示例相同，使用 `repeat: true`；不是仓库自带文件）。再在根目录把下一段配置保存为 `local-demo.json`；配置里的相对路径以配置文件所在目录为基准，所以脚本路径就是 `scripts/model-script.json`。

```json
{
  "repeat": true,
  "scripts": [
    [
      {"type": "text", "text": "I will click the button."},
      {"type": "function_args_done", "call_id": "call-1", "name": "click", "arguments": "{\"x\":120,\"y\":80}"},
      {"type": "completed"}
    ]
  ]
}
```

```powershell
New-Item -ItemType Directory -Force scripts | Out-Null
# 把上面的脚本 JSON 保存为 scripts/model-script.json，把下面的配置保存为 local-demo.json
cargo run --locked --manifest-path kernel/Cargo.toml --bin hr-host -- --config local-demo.json --self-test
```

<!-- example -->
```json
{
  "kernel": {
    "slots": 16,
    "admission": {"base_rpm": 60, "hard_rpm": 90, "concurrency": 4}
  },
  "device": {
    "kind": "browser",
    "node": "node",
    "adapter": "browser/adapter.mjs",
    "url": "browser/adapter-fixture.html",
    "headless": true
  },
  "model": {"kind": "script", "path": "scripts/model-script.json"},
  "programs": {"trusted": ["kernel", "any_click", "track_click"]},
  "tools": {"enabled": true},
  "triggers": [
    {
      "ring": "reactor",
      "owner": "host",
      "anchor": "self",
      "rights": ["fire", "renew", "commit", "inference", "hid", "view"],
      "root_grants": [
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "renew"}
      ],
      "source": {"kind": "periodic", "period_ms": 1000},
      "schedule": {"priority": 1, "missed": "skip"},
      "limits": {"max_fires": 600, "budget": {"rpm_class": "reserved"}},
      "target": {"kind": "llm"},
      "inference": {"effort": "high", "protocol": "functions"},
      "input": {
        "blocks": [{"kind": "text", "text": "Look at the page and act on what you see."}],
        "tools": {"tail": ["click", "fill"]}
      },
      "capture": {"feeds": [{"id": 1, "formats": ["raw"], "window": {"latest": {"count": 1, "max_age_ms": 500}}}]},
      "output": {"actions": ["click", "fill"]},
      "lifecycle": {"renew_mode": "auto"}
    }
  ],
  "panel": {"port": 17391},
  "obs": {"dir": "obs", "rotate_bytes": 8388608},
  "security": {
    "policy": {
      "rules": {
        "url_scheme": "off",
        "scene_not_foreground": "off",
        "target_identity": "off",
        "hit_test_missing": "off",
        "unidentified_target": "off"
      }
    }
  }
}
```

说明：本例把 `security.policy.rules` 里的 S01、S09、S20、S22、S23 关掉，是为了让无头浏览器里的本地 `file:` 页面上的坐标点击能通过提交点评估；这组开关只适合本地合成页。`budget` 省略，脚本化模型不需要模型上限。**预期结果（实测示例，不是固定轮数保证）：** `--self-test` 固定运行 8 秒，周期 Trigger 每 1000 ms 发射一次；在轻量本机、非 durable 的本节配置上，一次本地复跑与文档示例复跑均实际观察到 **8 个模型轮、8 次请求、`effects.applied:8`、`effects.dispatched:8`、`outcome:"stopped"`、退出码 0**，且无 `scripted transport has no script left`。但 8 不是契约：轮数取决于启动/首场景/首轮延迟、模型与适配器耗时以及停止时刻，可能只完成 7 轮或更少；**实际以摘要中的 `model.rounds`/`effects.applied` 与 JSONL 中按 `run_id` 分组的 `round.committed`、`round.finished` 为准，检查 `round.aborted`**；摘要新增的 `rounds_committed`/`rounds_aborted` 在同一 retained 快照上给出轮次终态计数，但 `events.dropped > 0` 时可能低估，见 §1 摘要语义。如果误用 `repeat:false` 的单脚本，脚本用尽后每个后续请求都会以 `scripted transport has no script left` 中止（实跑可表现为首轮点击成功后其余轮全部中止），而宿主仍以退出码 0 结束；**退出码 0 只表示正常停止，不代表每轮都成功，也不代表 applied 的工作都已提交**。`repeat:true` 保证每个实际发出的请求都有脚本可用，不保证固定完成多少轮。仓库不附带 `scripts/model-script.json`，上面的脚本块是需由操作者保存的完整内容；`kernel/tests/host_process.rs::the_documented_example_runs` 会自动从本文抽取脚本并运行该示例。

### 6.2 游戏页 + HTTP 模型

`functions` 是默认协议。启用 Core 或声明 Tail 时，如果 HTTP 端点配置不转发工具，配置校验会在启动设备和扣除轮次额度前拒绝。运行中的编辑仍按最终请求进行检查。

此例假设端点已经验证支持 Responses 函数调用，显式打开 `model.send_tools`。这个字段只控制发送，不授予工具权限，也不证明任何在线端点的能力。AMR 预设仍默认关闭。若端点只支持文本动作，保留关闭并为对应 Trigger 选择 `compact` 或有绑定的 `symbols`，不要给它分配需要发布宏的 Functions 任务。启用前先在可信端点验证工具定义、参数流与回执。

<!-- example -->
```json
{
  "kernel": {
    "slots": 32,
    "admission": {"base_rpm": 600, "hard_rpm": 720, "concurrency": 6}
  },
  "device": {
    "kind": "browser",
    "node": "node",
    "adapter": "browser/adapter.mjs",
    "url": "https://game.example/play",
    "headless": false,
    "user_data_dir": "profiles/game",
    "channel": "chrome"
  },
  "model": {
    "kind": "http",
    "provider": "opendesign-amr",
    "send_tools": true,
    "model": "minimax-m4",
    "key_env": "HRT_MODEL_KEY",
    "effort": "high",
    "max_output": 4096,
    "target_ttfa_ms": 800
  },
  "programs": {"trusted": ["kernel", "any_click", "track_click"]},
  "tools": {"enabled": true},
  "triggers": [
    {
      "slot": 0,
      "ring": "supervisor",
      "management": true,
      "owner": "host",
      "anchor": "base",
      "rights": ["fire", "renew", "commit", "inference", "hid", "view", "signal"],
      "root_grants": [
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "new", "level": "manage_manage"},
        {"holder": "self", "target": "T2", "right": "write:source.period_ms", "level": "manage_manage"}
      ],
      "source": {"kind": "periodic", "period_ms": 1000},
      "schedule": {"priority": 2, "missed": "skip"},
      "limits": {"max_fires": 3600, "budget": {"rpm_class": "reserved"}},
      "target": {"kind": "llm"},
      "inference": {"effort": "high", "protocol": "functions"},
      "input": {
        "blocks": [{"kind": "text", "text": "Coordinate the round. Write macros for the fast loop."}],
        "tools": {"tail": ["click"]}
      },
      "capture": {"feeds": [{"id": 1, "formats": ["raw", "grid"], "window": {"latest": {"count": 2, "max_age_ms": 800}}}]},
      "output": {"actions": ["click"], "lifecycle": ["renew", "stop"]},
      "lifecycle": {"renew_mode": "auto"}
    },
    {
      "slot": 1,
      "ring": "reactor",
      "owner": "T1",
      "anchor": "T1",
      "rights": ["fire", "renew", "commit", "inference", "hid", "view"],
      "root_grants": [
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "renew"}
      ],
      "source": {"kind": "periodic", "period_ms": 250},
      "schedule": {"priority": 1, "missed": "skip"},
      "limits": {"max_fires": 14400, "budget": {"rpm_class": "reserved"}},
      "target": {"kind": "llm"},
      "inference": {"effort": "low", "protocol": "functions"},
      "input": {
        "blocks": [{"kind": "text", "text": "React to what changed in the last quarter second."}],
        "tools": {"tail": ["click", "press"]}
      },
      "capture": {"feeds": [{"id": 1, "formats": ["flow"], "window": {"latest": {"count": 2, "max_age_ms": 300}}}]},
      "output": {"actions": ["click", "press"]},
      "lifecycle": {"renew_mode": "auto"}
    }
  ],
  "panel": {"port": 17391, "addr": "127.0.0.1"},
  "obs": {"dir": "obs", "file": "events.jsonl", "rotate_bytes": 16777216, "max_backups": 8},
  "security": {
    "policy": {
      "allowed_hosts": ["game.example"],
      "title_pattern": "Game*"
    }
  },
  "budget": {
    "model": {"name": "minimax-m4", "context": 1000000, "max_output": 256000, "default_output": 2048}
  }
}
```

说明：`T1`（Ring 1）每 1 秒一轮，`T2`（Ring 2）每 250 ms 一轮，合计 300 RPM，在 `base_rpm` 600 以内。`https://game.example/play` 是占位地址，换成真实站点时把 `security.policy.allowed_hosts` 与 `title_pattern` 一起改。密钥从环境变量 `HRT_MODEL_KEY` 读取，配置文件里没有密钥。

## 7. 常见错误

| 错误输出 | 原因 | 改法 |
|---|---|---|
| `kernal: unknown field` | 段名或字段名拼错 | 按字段表改名 |
| `kernel.slots: expected uint, got a string` | 类型不对 | 按字段表的类型写 |
| `triggers[0].limits: at least one of max_fires and expires_at_us must bound the instance (limits.unbounded)` | Trigger 没有寿命上限 | 写 `limits.max_fires` 或 `limits.expires_at_us` |
| `triggers[0].limits.budget.rpm_class: this source and target need rpm_class=reserved (limits.budget.rpm_class.mismatch)` | 周期模型 Trigger 的配额类别不对 | 周期 + 模型写 `reserved` |
| `triggers[0].target.program.id: program 7 is not installed by this host (installed: 18446744073709551615)` | 引用了宿主没有的程序 | 用 Kernel Program 的 id `18446744073709551615`、工具程序或托管版本号 |
| `triggers[0].target.program.function: the Kernel Program exports no entry 'fly'` | 内置入口名不存在 | 用 `click`、`dbl_click`、`type`、`press`、`key_up`、`hold_key`、`hold_button`、`move`、`drag`、`scroll`、`hover`、`focus`、`virtual_click`、`speak`、`display`、`announce`、`capture` |
| `triggers[0].anchor: anchor 'T9' names no Trigger this configuration registers` | 锚点指向不存在的 Trigger | 改成 `base`、`self` 或本配置登记的 `T<n>` |
| `triggers[0].target.kind: the target is the model but 'model' is null` | 模型目标但没有配模型 | 配 `model`，或把目标改成程序 |
| `triggers[0].inference.effort: effort 'none' is not allowed for model 'minimax-m4' (allowed: low, medium, high, xhigh, max)` | 思考强度不在供应端白名单里 | 写 `inference.effort` 或 `model.effort` |
| `model.key_env: no key source: set 'key_env' (an environment variable name) or 'key_file' (a path)` | 没有密钥来源 | 二选一 |
| `model.key_env: environment variable 'HRT_MODEL_KEY' is not set` | 变量没设 | 在启动宿主的环境里设置 |
| `model.base_url: plain http is only allowed for loopback addresses` | 端点不是 https | 用 https；本机回环地址可用 http |
| `kernel.admission.voice_slots: the voice reservation needs both voice_rpm and voice_slots, or neither` | 语音预留只写了一半 | 两个都写或都不写 |
| `triggers[1].limits.budget.rpm_class: only one Trigger may own the reserved voice lane; \`triggers[0]\` already declares rpm_class=voice` | 多个 Trigger 同时声明 `rpm_class=voice`（内核只有一个语音预留 owner） | 只留一个 voice Trigger；旧 owner 停止/删除/撤权/到期释放后，新的 voice Trigger 才可绑定 |
| `triggers[1].limits.budget.burst: only one Trigger may hold the temporary raise; \`triggers[0]\` already declares limits.budget.burst` | 多个 Trigger 同时声明 `burst`（内核只有一个临时提额 owner） | 只留一个 burst Trigger；TTL 到期或旧 owner 修改/撤权释放后，新 owner 才可绑定 |
| `device.url: '…' is not a file` | 本地页面路径不存在 | 路径相对配置文件所在目录 |
| `panel.addr: the panel binds loopback addresses only` | 面板地址不是回环 | 用 `127.0.0.1` 或 `::1` |
| `programs.managed.submissions[0].trust: untrusted sources are never deployed` | 提交了不可信源码 | 只提交宿主操作者审查过的源码 |
| `triggers[1].root_grants[0].holder: Ring reactor may not manage Ring supervisor` | 根授权逆着 Ring 方向 | 让持有者的 Ring 不低于目标的 Ring |
| `triggers[0].input.blocks[0].source: program 999 is not installed by this host` | 输入块引用了宿主没有的程序 | 写已安装程序的 `program:<id>.<name>` |
| `triggers[0].input.blocks[1].source: sql program \`daily\` is not defined under sql_programs` | 输入块引用了未定义的 SQL 程序 | 在 `sql_programs.programs` 里定义它或改名 |
| `triggers[0].input.blocks[1].source: sql program \`daily\` is invalid: ...` | SQL 程序定义非法 | 按 `sql_source::Program` 限额修正 `query` / `bindings` / `nodes` |
| `triggers[0].target.exclusive_instance: an exclusive instance needs the managed program to itself: only one Trigger may bind it` | 多个 Trigger 共享托管程序，其中一个要求独占 OS 实例 | 只留一个 Trigger，或去掉 `exclusive_instance` |
| `triggers[0]: admission` | 登记时内核准入拒绝（周期模型 Trigger 的频率超过 `base_rpm`） | 降低频率或提高 `kernel.admission` |


> 持久 checkpoint、配置约束、实际重启与 `--recovery-check`/`--recovery-resume` 走查见 [恢复指南](RECOVERY.md)。


