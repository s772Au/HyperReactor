# `hr-host voice-query`：显式 offline operator transcript/file/stdin → `VoiceGate` → 正式 Host voice lane（Phase127/131/132/133）

`hr-host voice-query` 是一个**显式、一次性的 offline operator 模式**：操作者明确给出可信本地 transcript（命令行文本、本地文件、标准输入原文或标准输入 JSON 数组），CLI 在进程内通过 `VoiceGate::query` 或 `VoiceGate::query_final` 构造 `VoiceIndication`，再调用正式 `Host::voice_indication` 的 voice 通道。它不读取麦克风、不做 ASR/TTS、不启动设备适配器、不读取模型脚本、不访问 HTTP/网络，也不新增任何 Trigger 权限。只有实际内置 `ScriptedTransport` 收到正式 `ModelRequest`，且其 route 与末尾 `voice_query` payload 的 transcript/截断 bounds 逐字段核验通过后，才输出成功记录。

## 运行示例

在仓库根目录执行下面的命令。它使用[随附的配置](../kernel/examples/voice-query.json)，无需另建模型脚本。

```sh
cargo run --locked --manifest-path kernel/Cargo.toml --bin hr-host -- voice-query --config kernel/examples/voice-query.json --final --transcript "请继续。" --utterance-id 1 --transcript "刚才讲到哪里了？" --utterance-id 2
```

预期看到两条 `voice_request`，各有独立的 `round`，且 `round_status` 都是 `committed`。最后的 `summary` 应有 `requests=2` 和 `final_committed=2`。要测试转写器的输出，可以用单独的一对 `--transcript-file - --utterance-id 1` 替换示例中的两对输入，并在写完标准输入后关闭管道。

这份配置只供 `voice-query` 使用。它只给一个 Reactor 授予 `fire`、`commit` 和 `inference`，每次运行最多触发八次。内置脚本只发完成事件，故示例显式使用 `renew_mode=auto`。改回默认的 `explicit` 后，沉默可能引发额外的确认轮次，命令会因收到多个请求而报 `unexpected_requests`。脚本路径和设备网址只用于配置校验。

### 用一个管道传入多条终稿

转写器可以用 `--stdin-json` 一次传入 1 到 8 条文本，避免为每条终稿单独启动进程或创建文件。下面的命令使用同一份随附配置。

```sh
printf '%s\n' '["Please continue.","What did you say?"]' | cargo run --locked --manifest-path kernel/Cargo.toml --bin hr-host -- voice-query --config kernel/examples/voice-query.json --stdin-json --utterance-id 17 --utterance-id 9 --final
```

PowerShell 可将管道左侧替换为单引号包裹的 JSON 数组字符串。输入使用 UTF-8。第一条回执的 ID 应为 17，第二条应为 9。两条各自核对模型请求与本轮提交。

- 把每个 ID 作为独立的 `--utterance-id` 参数给出。数组顺序决定配对顺序，ID 无需排序。一个数组只占一次标准输入读取，读完后需要关闭管道。
- 数组元素必须都是字符串。JSON 转义在逐条校验前解码，换行可以写成 `\n`。整个输入连同引号、括号、转义和空白共用 1,048,576 字节上限。配置中的 `voice.max_utterance_bytes` 仍作用于解码后的每条文本。
- 数量不符、类型错误、JSON 残缺或多出第二个值都会返回 `invalid_transcript_batch`，退出码为 4。构造 Host 前会检验整个输入及每条 Gate 参数。进入 Host 后各轮依次独立提交，后续失败不会撤销先前已提交的轮次。
- 不传 `--final` 时仍执行原来的去重规则。若要把整个 JSON 文档当成一条文本，请使用 `--transcript-file -`。

### 按转写时间检查哪些结果会迟到

[双工回放样例](../research/duplex/replay/README.md)用合成片段演示识别与判决如何排队。默认输出只含时间和状态。显式选择 `--finals` 时，样例把每句话的终稿按输入顺序组成上面的数组。操作者仍须指定每条的 `--utterance-id` 和 `--final`。回放时间不进入 Host，部分转写和判决建议也不会发给它。

## 1. 命令与参数
```text
hr-host voice-query --config <host.json> (--transcript <text> | --transcript-file <path|->) --utterance-id <ID>
                      [(--transcript <text> | --transcript-file <path|->) --utterance-id <ID> ...]
                      [--confidence <0..1>] [--final] [--stdin-timeout-ms <1..=600000>]
hr-host voice-query --config <host.json> --stdin-json --utterance-id <ID> [--utterance-id <ID> ...]
                      [--confidence <0..1>] [--final] [--stdin-timeout-ms <1..=600000>]
```
- `--final` 只可出现一次，对本次命令的所有输入生效。每个输入都应是独立发言的终稿，使用不同的 `--utterance-id`。省略时仍发送普通 Query，输出字段不变。
- 必须给出 `--config`、至少一个文本来源和 1 到 8 个 `--utterance-id`。`--stdin-json` 只能出现一次，禁止与 `--transcript` 或 `--transcript-file` 混用。缺参、重复使用单次选项、未知参数、无法解析的数值、空文件路径、超过数量上限、多个原文标准输入等用法错误均在读取配置或标准输入前返回退出码 2。`--help` 显示用法并返回 0。
- 未指定 `--stdin-json` 时，`--transcript`、`--transcript-file <path>` 和 `--transcript-file -` 可以混用。按出现顺序将每个来源与对应的 ID 配对，数量不符返回退出码 2。第 i 对默认使用 `VoiceGate::query(seq=i+1, utterance_id, transcript, confidence, at_us)`，指定 `--final` 时用相同参数调用 `VoiceGate::query_final`。`--confidence` 是可选全局值，同时用于本调用所有 Query（不提供则 payload 不含 confidence）。
- 唯一的语音接收者、通道、RPM、槽位和权限由配置与 Host 决定。输入只能提供转写文本。仅 `--transcript-file -` 和 `--stdin-json` 会读取标准输入。命令不会自动扫描文件或询问操作者。
- **`--transcript-file` 的读取边界与错误**：路径必须指向存在的 regular file（目录/其它类型拒绝）。读取只发生在 config/offline 限制通过之后、任何 Host 创建之前；每文件用 `File::take(MAX_UTTERANCE_BYTES_HARD + 1 = 1,048,577)` 的**有界读取**，不按 metadata 大尺寸分配/整读；读到超过 `1,048,576` 字节即 typed `transcript_too_large`。≤硬限的 UTF-8 文件交给真实 `VoiceGate::query` 做通常的 empty/whitespace/confidence/硬限校验；无效 UTF-8 typed `transcript_file_not_utf8`。缺失→`transcript_file_not_found`，目录/非regular→`transcript_file_not_regular`，metadata/open/read失败→`transcript_file_unavailable`/`transcript_file_open_failed`/`transcript_file_read_failed`。这些文件错误都是 exit4、零 Host、零请求、无 success summary；typed 与 stderr 为固定有界文案，**不回显 transcript 内容，也不回显文件路径**（argv 中路径本身受 OS 进程列表/审计可见性约束）。目录检查用 metadata；不跟随冻结/不加锁，文件在打开/读取间改写仍是 operator 自担的本地文件，不是不可变快照。
- **literal `--transcript-file -` 的 stdin 读取边界**：在 `--transcript-file` 后只有字面值 `-` 是 stdin（普通文件名/路径仍按 regular file 处理，不存在该名字的歧义）；每 invocation 最多一个 stdin 源，多个 stdin 源在 parse 阶段 usage exit2，不读 config/不建 Host/**不消费 stdin**。stdin 使用 **bounded reader worker thread**：worker 内用 `stdin.lock().take(MAX_UTTERANCE_BYTES_HARD + 1 = 1,048,577)` 包住 `Vec::new()` 后 `read_to_end`（**无 metadata/无按大小预分配**，读到 EOF 或 cap），把读取结果经容量1的 `std::sync::mpsc::sync_channel(1)` 发给调用线程；调用线程用 `recv_timeout(Duration::from_millis(timeout_ms))` 等待。超过 `1,048,576` bytes 即 typed `transcript_too_large`（与文件同码），不再读 pipe 的剩余部分并退出（上游写者可能见 broken pipe）。read 错误→静态 typed `transcript_file_read_failed`（不含内容/路径）；invalid UTF-8→`transcript_file_not_utf8`（stdin 文案）；empty/纯空白仍交真实 `VoiceGate::query` 返回 `empty_transcript` 零 Host。所有 stdin 读取错误同样 exit4、零 Host、零请求、无 summary，typed/stderr 固定有界、不回显内容。读取顺序是 config/offline 限制之后、按 pair 顺序（stdin 在序列中的位置）与普通文件依次读取，均在 Host/gate prevalidation 前；stdin 单次读取，不重放，不交互。
- **stdin wall-clock timeout（Phase133）**：`--stdin-timeout-ms` 只限制 stdin 读取的 **wall-clock** 预算，默认 **30000 ms**，可选 **1..=600000 ms**；须搭配 `--transcript-file -` 或 `--stdin-json`（否则 usage exit2 zeroHost），且只作用于该 stdin 读等待，**不覆盖 config 解析/读取、Gate 预校验、Host::try_new、host.step/模型等待、5s SETTLE_TIMEOUT 或 stdout 写入**（这些原有边界不变）。若 worker 在预算内未送出完整结果，调用线程返回 `Failure(kind="transcript_stdin_timeout")`：exit4、**stdout 只有一条 error JSONL**（含 `queries_planned`、`queries_processed:0`、`requests_emitted:0`；无 voice_request/summary/任何请求）、零 Host、零请求；typed/stderr 固定有界文案**不回显 stdin 内容/路径/raw**。worker 的部分已读字节不会被接受、emit 或算作数据。
- **超时不是取消/撤回**：timeout 仅表示调用方不再等待 stdin 结果；它不合作式 cancel/不中断 OS read、不关闭/解锁 stdin（detached worker 仍可能阻塞在 OS read）；不会撤回截止前已经完整送达并继续处理的数据/成功记录（若完整结果在超时前被接收，则按正常成功/错误路径继续；本 one-shot 在 Host 前解析所有源，因此 stdin 超时分支本身必然 zeroHost/零请求/无早先请求可撤回）。
- **进程退出清理边界**：调用线程返回 `transcript_stdin_timeout` → `voice_query_cli::run` 返回 exit4 → `kernel/src/bin/hr-host.rs::main`（:2874-2881）直接 `return ExitCode::from(voice_query_cli::run(&raw[1..]) as u8)`；CLI 进程 main 返回后进程退出，OS 终止全部线程，包括仍阻塞的 stdin helper（这是进程级清理，**不是协作取消、不是主动 unlock/关闭阻塞 read**）。`hr-host` 没有被嵌入的长驻 daemon/库运行模式、没有 worker join/cancel API/后台清理服务；若未来在长驻进程中直接调用该模块，仅靠本 CLI timeout 不能保证 helper 持久终止，未支持/未测试。
- **不是实时/no-hang 保证**：`recv_timeout` 是 wall-clock 截止，受 OS suspend/hibernate、调度饥饿/延迟、时钟粒度/VM暂停影响；可能晚于配置毫秒数才返回，超时后进程退出也可能被调度延迟；不能把本机制称为 hard real-time、严格上界 or no-hang/cannot-hang。默认30s/自定义预算降低 open pipe/TTY 无 EOF 的阻塞风险；调用者仍应使用写完即关闭 EOF 的 closed EOF/heredoc/redirection，open pipe/TTY 写者不足 cap且不关 EOF 会在预算后 timeout 而非无限等待（正常调度下）。
- **明文与隐私披露**：内联 `--transcript` 明文在 argv 中；`--transcript-file` 避免 transcript 正文出现在 argv，但**普通文件是 at-rest 明文**，由 OS 文件权限/磁盘/备份/交换/审计策略保护，CLI 不做加密、匿名化、脱敏或安全擦除；文件/stdin 路径（含 `-`）与 flag 出现在 argv。**stdin 方式避免 transcript 正文进 argv 也不由 CLI 创建/落盘文件，但上游 pipe producer/源文件/heredoc/父进程/OS内存/swap/日志/审计/终端记录不在 CLI 控制内**；CLI 不加密/匿名化/安全擦除/脱敏，CLI stdout 的 SHA-256 摘要不是匿名化（短文本可被字典验证），stdin 可能被管道另一端/OS 记录或保留。成功 stdout 只含长度/布尔/摘要/route/host 计数，**不回显 transcript 原文、文件内容或路径**。

## 2. 显式 offline 限制（配置仍由正式 `HostConfig::check` 验证）
- 离线命令对每条获准 Query 只核验一个模型请求。若同时开启 `voice.enabled`、`capture.change.enabled`、`capture.change.voice_query_anchor`，且有已启用并持有 VIEW 与 CAPTURE 的 frame_change 模型 Trigger，命令会在读取文件或 stdin 前返回 `unsupported_config`（exit4、零请求）。这样可以避免额外的异步模型请求。正式 Host 允许此组合，见 [CHANGE.md](CHANGE.md)。
- 校验使用本次 operator 动作新建的 `MonotonicClock` 的真实 elapsed µs 作为 `HostConfig::check` 的初始 instant；为让一次动作可审计，额外拒绝（typed `unsupported_config`、零请求 exit4）：`clock.start_us != 0`、不是恰好单个 `kind:"script"` model 或存在 `model_routes`（HTTP/混合模型）、archive 非 `ephemeral` 或有 durable path、`checkpoint.mode != off`、配置了 `programs.managed`。managed Trigger 在登记前拒绝。
- **不读取或执行 `model.path` 指向的脚本内容**；使用内置真实 `ScriptedTransport::repeating([Completed{usage:None}])` 承接该声明 route，只记录实际 `ModelRequest` 并回一个无工具调用 Completed。没有 HTTP、provider SDK、key、网络或真实模型推理。
- 设备使用 in-process `RecordingDevice`（不启动用户配置的 adapter/browser）；输出 `NullOutput`；不创建 panel/JSONL daemon/托管子进程。Host 自身默认 ephemeral archive 是私有临时 SQLite（正常 shutdown 清理），不是 durable archive；transcript payload 按 VOICE 契约只进入该次出站请求，不写入归档/history/事件/磁盘。
- 配置里的全部静态 planned Trigger 通过 `register_planned` 登记；配置显式 `root_grants` 仅在相关 holder/target 已登记后逐条 `allow_root`，不合成、不扩大、不修改配置权限。未授予 `inference` 的 voice Trigger、错误 Ring/channel/未绑定 owner 等负例由正式 Host 拒绝，零请求。
- `voice.enabled=false` **不被 CLI 预先绕过或改写**：Host 仍构造并收到真实 `VoiceGate` Query，由 `Host::voice_indication` 按原语义拒绝 `voice_disabled`，无事件、无请求；CLI 只输出 typed error，绝不输出成功 summary。

## 3. 真实路径、原语义与成功证明
1. 先完成正式 `HostConfig::check` 与 offline 限制；随后按 pair 顺序解析所有文件/stdin 源（普通文件有界读取，或 stdin worker 内 `stdin.lock().take(1,048,577)` 有界读取 + mpsc `recv_timeout(--stdin-timeout-ms，默认30000ms)`；文件/stdin错误/超时 typed/零 Host；多个 stdin 源已在 parse 阶段 usage exit2 不消费 stdin），再**在任何 Host 构造前**对全部待发对调用所选的 `VoiceGate::query` 或 `VoiceGate::query_final` 做纯构造校验（seq、正整数 utterance_id、非空/非纯空白 transcript、≤1 MiB 硬限、有限 0..=1 confidence）；任一失败即 typed error（如 `empty_transcript`/`invalid_confidence`/`transcript_too_large`）、exit4，不创建 Host、零请求。空文件由真实 gate 返回 `empty_transcript`；超过硬限的文件在绑定读取后以 `transcript_too_large` 零 Host 拒绝。
2. 需要 Host 时构建 `Host::try_new` 并用正式 registry/self-test scene 观察；然后每个 Query 独立按顺序执行。第 i 个 Query 在紧接着构造前读取真实 `MonotonicClock::now_us()` 作为 `at_us`（本地 operator 动作 elapsed 时间戳，只作 payload 数据；不是麦克风/硬件 capture、ASR 时间、wall-clock 或 pacing），并用预检时相同的方法取得实际 `VoiceIndication`。
3. 将该 indication 直接交给 `Host::voice_indication(indication, now)`。Host 原样执行 `voice.enabled`、`seq > last_seq`、owner/Ring/channel/`fire`+`inference`+`commit` 权限、voice RPM/slots 准入、`max_pending`、partial/合并、有界 dedupe、`max_utterance_bytes` UTF-8 截断、`empty_after_limit`、voice lane 与真实模型轮次。CLI 不复制、不替代这些状态机，也不调用内部旁路。
4. `Accepted`（`ack.round` 必须存在）：有界（5 s wall）pump `host.step(clock.now_us())` 直到真实 `ScriptedTransport.requests().len()` 恰增 1 且 `rounds`/`llm_rounds` 清空。读取该实际 `ModelRequest`：
   - `request.provider/model` 必须精确等于 resolved 的 Script 声明 `provider/model`；
   - 请求 `input` 中必须恰有一个 `voice_query` 数据值，位于最后的 `role=user` 项、type 为 `input_text`（`host::llm` 正式追加位置；其后的时钟 notice 可仍在同一 content 数组）；
   - payload 必须恰为 `voice_query` 包装对象内的 6 个字段（给了 confidence 则 7 个）：`utterance_id`、`seq`、`at_us`、`text`、`truncated`、`original_bytes`，以及存在时的 `confidence`，字段值逐项与 operator 输入、gate seq/at_us 和 `truncate_utterance(transcript, config.voice.max_utterance_bytes)` 的期望相等；无额外字段、无第二个 payload；
   - `VoiceAck` 的 `seq`/`utterance_id`/`round`/`text_bytes`/`original_bytes`/`truncated` 必须与核验后的 payload/期望 bounds 一致。
   加 `--final` 时，CLI 还会把原始回执和本次 Host 的事件快照交给 [`final_query_progress`](VOICE.md)。只有确认终稿已关闭、同一 Trigger 的同一轮已提交，才报告成功。已派发并核验请求后，若该轮中止则返回 `final_round_aborted`，若缺少匹配证据则返回 `final_commit_unverified`。两者都以 4 退出，不输出该条成功记录或汇总。请求本身未通过核验时优先报告原有的请求错误。
   全部通过才 emit 一条 `voice_request` 记录并计入 accepted；这也是该记录唯一来源。
5. 默认模式的 `Duplicate`：不调用 transport 再次发送；确认真实 transport 请求数未增加（`new_requests:0`、`requests_so_far` 与已发相等），emit 一条 `duplicate` 记录。它只表示 Host 的既有幂等 no-op（例如首条已立即启动后的同 `utterance_id` 迟到修订不会改写已发请求）；不产生成功请求证据，也不计 accepted。
6. `Rejected`（如 `voice_disabled`、`no_inference`、`wrong_channel`、`no_voice_owner`、`empty_after_limit`、`queue_full`、`estopped`）→ typed error、exit4、无成功记录/summary；其他 `Queued`/`Updated` 等非立即 Accepted 也 exit4 `voice_ack_not_accepted`（本 one-shot 不为等待/partial 改写伪造一次已发请求）。若一序列中较早 Query 已有真实请求后才失败，之前已输出的 `voice_request` 不撤回；error 的 `requests_emitted` 是实际 transport 记录数，且无 summary。
7. 全部 Query 处理完后检查 `host.model_counters()` 的 requests/rounds 与 accepted 数、真实 transport 记录数完全相等，并确保所有 rounds 已清空，才 emit summary；否则 typed `request_count_mismatch`/`rounds_not_settled`、exit4、无 summary。

## 4. stdout JSON Lines 契约：`hyperreactor.kernel.voice-query/1`
所有 stdout 行均单行 JSON，含 `schema`、`event`、`mode:"offline_operator_one_shot"`、`offline_scripted:true`、`diagnostic_only:false`；error 追加 typed 到 stderr 并以 exit4 结束。

### 终稿回执

例如，`hr-host voice-query --config host.json --final --transcript-file - --utterance-id 12` 会把标准输入作为一条完整发言。成功的 `voice_request` 增加 `query_final: true` 和 `round_status: "committed"`，`summary` 增加 `final_committed` 计数。模型收到的 `voice_query` 数据结构保持不变。提交回执只证明模型轮次的结局，设备动作需要另查动作回执。

在同一条 `--final` 命令中重复使用已关闭的 ID，Host 会拒绝之后的输入并报告 `utterance_finalized`。CLI 输出 `voice_rejected` 并以 4 退出。之前已核验的记录保留，不重复派发，也不输出汇总。此命令按顺序逐条等候，每条都需立即准入。要合并仍在排队的修订，请使用 [Host 语音接口](VOICE.md)。

### `voice_request`（每个经实际请求核验的 Accepted Query 恰一条）
```json
{"schema":"hyperreactor.kernel.voice-query/1","event":"voice_request","mode":"offline_operator_one_shot","offline_scripted":true,"diagnostic_only":false,"query_index":0,"seq":1,"utterance_id":42,"owner_trigger":"T1","channel":"voice-in","at_us":12345,"round":1,"ack_kind":"accepted","ack_reason":null,"original_bytes":N,"request_text_bytes":M,"truncated":false,"original_text_sha256":"…","request_text_sha256":"…","confidence":0.82,"request_index":0,"requests_so_far":1,"provider":"offline-voice","model":"scripted-voice","request_voice_query_count":1,"request_transcript_verified":true,"route_verified":true}
```
- `original_bytes`/`request_text_bytes`/`truncated` 来自 operator 原字节数（内联文本或文件字节，含文件内换行/引号/Unicode，不做 trim/换行转换）与配置 `voice.max_utterance_bytes` 的 UTF-8 边界截断；`original_text_sha256` 是输入 transcript UTF-8 字节摘要，`request_text_sha256` 是实际请求 payload.text UTF-8 字节摘要（均非原文）。`confidence` 未给出时为 `null`；payload 中则应缺该 key。
- `provider`/`model` 是实际 `ModelRequest` 值且已等于配置 Script 声明；`round`/`owner_trigger`/`channel` 是本次真实 Host voice 路径的 ack/resolved 身份。示例数字仅示意。
### `duplicate`（Host 确认的无新请求 no-op）
`event:"duplicate"`、`query_index`、`seq`、`utterance_id`、`owner_trigger`、`channel`、`at_us`、`ack_kind:"duplicate"`、`ack_reason`、`queue_len`、`requests_so_far`、`new_requests:0`、`request_index:null`；没有 payload/摘要或成功请求声明。
### `summary`（仅全部 Query 为 Accepted 或 Duplicate 且核验/计数一致后）
`event:"summary"`, `status:"ok"`, `voice_enabled:true`, `voice_owner`, `channel`, `queries`, `accepted`, `duplicates`, `rejected:0`, `requests`（实际 transport 记录总数）, `host_model_requests`, `host_model_rounds`, `provider`, `model`, `route_verified:true`, `request_transcript_verified:true`, `transport:"in-process ScriptedTransport Completed only (no HTTP/network/key/tool calls)"`, `clock:"std::time::Instant-backed MonotonicClock"`, `at_us_semantics:"elapsed microseconds at the trusted local operator voice_indication; not microphone/hardware capture, ASR timestamp, wall-clock or pacing"`, `asr_or_microphone:false`, `transcript_printed:false`。
### `error`（typed、单行 JSON、stderr 人读、exit4；无 summary）
`event:"error"`, `kind`, `typed`（UTF-8 安全截到 384 字节 + `...(truncated)`）, `queries_planned`, `queries_processed`, `requests_emitted`（实际 transport 请求记录数）。kind 包括 `invalid_transcript_batch`（数组格式或数量）、`empty_transcript`/`transcript_too_large`/`invalid_confidence`/`invalid_sequence`/`invalid_utterance`（VoiceGate/硬限）、`transcript_file_not_found`/`transcript_file_unavailable`/`transcript_file_not_regular`/`transcript_file_open_failed`/`transcript_file_read_failed`/`transcript_file_not_utf8`（文件/stdin读取；worker启动失败或异常结束也静态映射到 transcript_file_read_failed）、`transcript_stdin_timeout`（stdin读预算耗尽；stdout单条error，zeroHost/zeroReq）、`config_io`/`config_invalid`/`unsupported_config`/`unsupported_managed_trigger`/`trigger_registration_refused`/`grant_refused`/`host_startup`/`scene_unobserved`、`voice_rejected`/`voice_ack_not_accepted`、`voice_ack_mismatch`/`request_not_emitted`/`request_timeout`/`unexpected_requests`/`request_route_mismatch`/`request_payload_mismatch`/`request_count_mismatch`/`rounds_not_settled`/`output_io` 等。transcript 文件错误 typed/stderr 固定文案不含路径/内容；typed/JSON也不含 transcript 原文。

## 5. 验证范围与已知边界
- 真实进程测试 `kernel/tests/voice_query_cli.rs`：`hr-host` 启动真实 binary，临时 config 由正式 HostConfig/TriggerConfig 序列化；保留 Phase127 argv 覆盖：valid（Unicode/引号/反斜杠、confidence、actual route+payload 核验与 summary）、duplicate（同 utterance 第二条迟到修订 no-op、仅一实际请求、无原文回显）、overlong（配置 max 4 bytes 将 12-byte 中文截成 3-byte 首字符并验证 actual payload truncated/original/bytes/hash；limit1 产生 empty_after_limit 时 exit4 零请求无 summary）、empty（gate 拒绝、不建 Host、零请求无 summary）、disabled（Host `voice_disabled` 零请求无 summary）、缺 inference right（Host `no_inference` 零请求无 summary）、model_routes 拒。Phase131 新增真实临时文件覆盖：`--transcript-file` Unicode/换行/引号/反斜杠 actual hashes；多个文件顺序配对 + 配置 `max_utterance_bytes` UTF-8 截断与原字节/截断摘要；文件 duplicate 同 id 零新请求；inline 与 file 混合顺序 pair + 同 pair 双源 usage exit2 无 Host；空文件真实 gate `empty_transcript` 零 Host；>1MiB 文件有界读取 `transcript_too_large` 零请求；缺失/目录/无效 UTF-8 typed、path/content-free、零请求；stdout/stderr 无路径无原文，文件只读不变。Phase132 新增真实 piped-stdin（stdio 管道写入并关闭 EOF）覆盖：`--transcript-file -` Unicode/换行/引号/反斜杠 actual request hashes/bytes/counters 无原文回显；inline+stdin+regular file 三源按 pair 顺序混合、配置 max24 UTF-8 截断与原/请求摘要；空 stdin 真实 gate `empty_transcript` 零 Host；超硬限 stdin（`MAX_UTTERANCE_BYTES_HARD+65536` bytes）bounded cap 后 `transcript_too_large` 零请求无 marker 回显；invalid UTF-8 stdin→`transcript_file_not_utf8` 零请求；多个 `--transcript-file -` usage exit2 stdout 空、无 Host/无 stdin 消费、不 echo；旧 Phase127/131/132 19 个测试全部保留。Phase133 新增真实进程覆盖：父进程保持 stdin pipe 打开、写0字节且不关闭EOF，配 `--stdin-timeout-ms 100` 时 child 约115ms（测试允许<5s）exit4；stdout仅一条error kind `transcript_stdin_timeout`、queries_planned1/queries_processed0/requests_emitted0、typed含100ms/no Host/not cooperatively cancelled、无request/summary/raw/path；测试仅用测试侧wait-limit/kill防挂，不是产品取消。有效小 stdin 配自定义5000ms及上界600000ms均在计时内到达并走真实请求验证；默认30s旧 stdin测试（closed EOF/oversize cap）仍通过；`--stdin-timeout-ms` 0/600001/-1/非数字/缺值/重复/无stdin（inline或regular file）均usage exit2、stdout空、无Host、不读stdin；stdin error/UTF8/empty/oversize旧测试保留。docs明确wall-clock不是硬实时/no-hang，helper仅CLI进程退出清理、非协作取消。
- `stdin_json` 相关真实进程测试覆盖八条独立终稿、单条原文、同 ID 去重、混用拒绝、读取上限、末项错误和完整数组未关闭管道时的超时。
- 在 `kernel` 目录运行 `cargo test --locked --test voice_query_cli --test voice_control`，可核对实际请求、终稿提交、同 ID 迟到修订、原有去重行为以及 Host 的排队和中止回执。
- **不是**真实麦克风/ASR 识别质量、音频权限/consent capture、TTS、声卡、回环/跨进程 sidecar、真实供应商/HTTP、模型语义服从、多轮并发/RPM 排队/partial 更新的新端到端能力；这些仍按 `docs/VOICE.md` 的范围与未验证项。CLI 不新增任何语音识别或授权；RPM/slot/partial 等状态机保留在 Host 原实现，CLI 只在一次 order-preserving session 中调用它。
- **argv vs file vs stdin 的真实隐私边界**：内联 transcript 与 `--transcript-file` 的路径（含 `-`）都在 argv，可被本机进程列表/OS 审计可见；普通 file 内容不在 argv但文件是 plaintext at rest，OS 权限/磁盘/备份/交换/审计日志/崩溃转储/进程内存不由 CLI 保护；CLI 不做加密/匿名化、脱敏/安全擦除，也不加文件锁或不可变快照。stdin 避免 transcript 正文进 argv且 CLI 不创建/落盘文件，但**上游 pipe producer/源文件/heredoc/父进程/OS内存/swap/日志/审计/终端日志不在 CLI 控制内**；CLI 不加密/匿名化/安全擦除，stdout SHA-256 仅摘要，短文本可字典验证（不是匿名化）。stdin 是单次 EOF/cap 读取，超过 cap 只读前1,048,577 bytes后退出、余下不读（上游 may see broken pipe），不重放/不交互。**stdin 有默认30s/自定义 `--stdin-timeout-ms` 的 wall-clock读取预算，超时 typed `transcript_stdin_timeout` zeroHost；helper 由 CLI 进程退出清理，不是协作取消/unlock，不保证严格实时/no-hang；OS suspend/调度可延迟返回值**。stdout 有意不回显 transcript/URL/payload/路径；error typed bounded 且文件/stdin 错误不含路径/内容；序列多对时较早成功记录不撤回，但没有最终 summary 的退出仍为 exit4。
