# `hr-host voice-query`：显式 offline operator transcript/file → `VoiceGate` → 正式 Host voice lane（Phase127/131）

`hr-host voice-query` 是一个**显式、一次性的 offline operator 模式**：操作者明确给出可信本地 transcript（argv 内联文本或显式 `--transcript-file <path>` 文件），CLI 在进程内用真正的 `VoiceGate::query` 构造 `VoiceIndication`，再调用正式 `Host::voice_indication` 的 voice 通道。它不读取麦克风、不做 ASR/TTS、不启动设备适配器、不读取模型脚本、不访问 HTTP/网络，也不新增任何 Trigger 权限。只有实际内置 `ScriptedTransport` 收到正式 `ModelRequest`，且其 route 与末尾 `voice_query` payload 的 transcript/截断 bounds 逐字段核验通过后，才输出成功记录。

## 1. 命令与参数
```text
hr-host voice-query --config <host.json> (--transcript <text> | --transcript-file <path>) --utterance-id <ID>
                      [(--transcript <text> | --transcript-file <path>) --utterance-id <ID> ...] [--confidence <0..1>]
```
- `--config`、至少一个 transcript 源（`--transcript <text>` 或 `--transcript-file <path>`）和至少一个 `--utterance-id` 必填；`--help` 打印 usage exit0。缺参、未知 arg、重复 `--config`/`--confidence`、非数字 ID/confidence、`--transcript-file` 空路径或源/ID 数量不配对为 exit2 到 stderr usage，不创建 Host。
- 每对由一个源和一个 `--utterance-id` 组成：源按出现顺序（内联 `--transcript` 与文件 `--transcript-file` 共用同一个序列）与第 i 个 `--utterance-id` 配对，最多 8 对。**同一个 pair 只能有一种源，内联与文件互斥**；混用两种源为不同 pair 合法，顺序保持。给出两个源但只给一个 ID（或任何源数≠ID数）就是 usage exit2。第 i 对使用 `VoiceGate::query(seq=i+1, utterance_id, transcript, confidence, at_us)`。`--confidence` 是可选全局值，同时用于本调用所有 Query（不提供则 payload 不含 confidence）。
- 本命令没有 `--channel`、`--trigger`、`--seq`、Redirect/Stop、stdin 或任意授权开关：唯一 voice owner、`voice.channel`、RPM/槽位、权限全部由配置与正式 Host 决定；transcript/文件内容是操作者输入的数据，不是新的权利/Trigger 字段。**不从 stdin 读取，不自动扫描其它文件/环境变量/模型文本**。
- **`--transcript-file` 的读取边界与错误**：路径必须指向存在的 regular file（目录/其它类型拒绝）。读取只发生在 config/offline 限制通过之后、任何 Host 创建之前；每文件用 `File::take(MAX_UTTERANCE_BYTES_HARD + 1 = 1,048,577)` 的**有界读取**，不按 metadata 大尺寸分配/整读；读到超过 `1,048,576` 字节即 typed `transcript_too_large`。≤硬限的 UTF-8 文件交给真实 `VoiceGate::query` 做通常的 empty/whitespace/confidence/硬限校验；无效 UTF-8 typed `transcript_file_not_utf8`。缺失→`transcript_file_not_found`，目录/非regular→`transcript_file_not_regular`，metadata/open/read失败→`transcript_file_unavailable`/`transcript_file_open_failed`/`transcript_file_read_failed`。这些文件错误都是 exit4、零 Host、零请求、无 success summary；typed 与 stderr 为固定有界文案，**不回显 transcript 内容，也不回显文件路径**（argv 中路径本身受 OS 进程列表/审计可见性约束）。目录检查用 metadata；不跟随冻结/不加锁，文件在打开/读取间改写仍是 operator 自担的本地文件，不是不可变快照。
- **明文与隐私披露**：内联 `--transcript` 明文在 argv 中；`--transcript-file` 避免 transcript 版本出现在 argv，但**文件本身是 at-rest 明文**，由 OS 文件权限/磁盘/备份/交换/审计策略保护，CLI 不做加密、匿名化、脱敏或安全擦除；路径出现在 argv，成功 stdout 只含长度/布尔/SHA-256 摘要/route/host 计数，**不回显 transcript 原文、文件内容或路径**；SHA-256 只是摘要，短文本可被字典验证，不是匿名化/加密。

## 2. 显式 offline 限制（配置仍由正式 `HostConfig::check` 验证）
- 校验使用本次 operator 动作新建的 `MonotonicClock` 的真实 elapsed µs 作为 `HostConfig::check` 的初始 instant；为让一次动作可审计，额外拒绝（typed `unsupported_config`、零请求 exit4）：`clock.start_us != 0`、不是恰好单个 `kind:"script"` model 或存在 `model_routes`（HTTP/混合模型）、archive 非 `ephemeral` 或有 durable path、`checkpoint.mode != off`、配置了 `programs.managed`。managed Trigger 在登记前拒绝。
- **不读取或执行 `model.path` 指向的脚本内容**；使用内置真实 `ScriptedTransport::repeating([Completed{usage:None}])` 承接该声明 route，只记录实际 `ModelRequest` 并回一个无工具调用 Completed。没有 HTTP、provider SDK、key、网络或真实模型推理。
- 设备使用 in-process `RecordingDevice`（不启动用户配置的 adapter/browser）；输出 `NullOutput`；不创建 panel/JSONL daemon/托管子进程。Host 自身默认 ephemeral archive 是私有临时 SQLite（正常 shutdown 清理），不是 durable archive；transcript payload 按 VOICE 契约只进入该次出站请求，不写入归档/history/事件/磁盘。
- 配置里的全部静态 planned Trigger 通过 `register_planned` 登记；配置显式 `root_grants` 仅在相关 holder/target 已登记后逐条 `allow_root`，不合成、不扩大、不修改配置权限。未授予 `inference` 的 voice Trigger、错误 Ring/channel/未绑定 owner 等负例由正式 Host 拒绝，零请求。
- `voice.enabled=false` **不被 CLI 预先绕过或改写**：Host 仍构造并收到真实 `VoiceGate` Query，由 `Host::voice_indication` 按原语义拒绝 `voice_disabled`，无事件、无请求；CLI 只输出 typed error，绝不输出成功 summary。

## 3. 真实路径、原语义与成功证明
1. 先完成正式 `HostConfig::check` 与 offline 限制；随后按 pair 顺序解析所有文件源（有界读取、文件错误 typed/零 Host），再**在任何 Host 构造前**对全部待发对调用真实 `VoiceGate::query` 做纯构造校验（seq、正整数 utterance_id、非空/非纯空白 transcript、≤1 MiB 硬限、有限 0..=1 confidence）；任一失败即 typed error（如 `empty_transcript`/`invalid_confidence`/`transcript_too_large`）、exit4，不创建 Host、零请求。空文件由真实 gate 返回 `empty_transcript`；超过硬限的文件在绑定读取后以 `transcript_too_large` 零 Host 拒绝。
2. 需要 Host 时构建 `Host::try_new` 并用正式 registry/self-test scene 观察；然后每个 Query 独立按顺序执行。第 i 个 Query 在紧接着构造前读取真实 `MonotonicClock::now_us()` 作为 `at_us`（本地 operator 动作 elapsed 时间戳，只作 payload 数据；不是麦克风/硬件 capture、ASR 时间、wall-clock 或 pacing），并调用 `gate.query` 再次取得实际 `VoiceIndication`。
3. 将该 indication 直接交给 `Host::voice_indication(indication, now)`。Host 原样执行 `voice.enabled`、`seq > last_seq`、owner/Ring/channel/`fire`+`inference`+`commit` 权限、voice RPM/slots 准入、`max_pending`、partial/合并、有界 dedupe、`max_utterance_bytes` UTF-8 截断、`empty_after_limit`、voice lane 与真实模型轮次。CLI 不复制、不替代这些状态机，也不调用内部旁路。
4. `Accepted`（`ack.round` 必须存在）：有界（5 s wall）pump `host.step(clock.now_us())` 直到真实 `ScriptedTransport.requests().len()` 恰增 1 且 `rounds`/`llm_rounds` 清空。读取该实际 `ModelRequest`：
   - `request.provider/model` 必须精确等于 resolved 的 Script 声明 `provider/model`；
   - 请求 `input` 中必须恰有一个 `voice_query` 数据值，位于最后的 `role=user` 项、type 为 `input_text`（`host::llm` 正式追加位置；其后的时钟 notice 可仍在同一 content 数组）；
   - payload 必须恰为 `voice_query` 包装对象内的 6 个字段（给了 confidence 则 7 个）：`utterance_id`、`seq`、`at_us`、`text`、`truncated`、`original_bytes`，以及存在时的 `confidence`，字段值逐项与 operator 输入、gate seq/at_us 和 `truncate_utterance(transcript, config.voice.max_utterance_bytes)` 的期望相等；无额外字段、无第二个 payload；
   - `VoiceAck` 的 `seq`/`utterance_id`/`round`/`text_bytes`/`original_bytes`/`truncated` 必须与核验后的 payload/期望 bounds 一致。
   全部通过才 emit 一条 `voice_request` 记录并计入 accepted；这也是该记录唯一来源。
5. `Duplicate`：不调用 transport 再次发送；确认真实 transport 请求数未增加（`new_requests:0`、`requests_so_far` 与已发相等），emit 一条 `duplicate` 记录。它只表示 Host 的既有幂等 no-op（例如首条已立即启动后的同 `utterance_id` 迟到修订不会改写已发请求）；不产生成功请求证据，也不计 accepted。
6. `Rejected`（如 `voice_disabled`、`no_inference`、`wrong_channel`、`no_voice_owner`、`empty_after_limit`、`queue_full`、`estopped`）→ typed error、exit4、无成功记录/summary；其他 `Queued`/`Updated` 等非立即 Accepted 也 exit4 `voice_ack_not_accepted`（本 one-shot 不为等待/partial 改写伪造一次已发请求）。若一序列中较早 Query 已有真实请求后才失败，之前已输出的 `voice_request` 不撤回；error 的 `requests_emitted` 是实际 transport 记录数，且无 summary。
7. 全部 Query 处理完后检查 `host.model_counters()` 的 requests/rounds 与 accepted 数、真实 transport 记录数完全相等，并确保所有 rounds 已清空，才 emit summary；否则 typed `request_count_mismatch`/`rounds_not_settled`、exit4、无 summary。

## 4. stdout JSON Lines 契约：`hyperreactor.kernel.voice-query/1`
所有 stdout 行均单行 JSON，含 `schema`、`event`、`mode:"offline_operator_one_shot"`、`offline_scripted:true`、`diagnostic_only:false`；error 追加 typed 到 stderr 并以 exit4 结束。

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
`event:"error"`, `kind`, `typed`（UTF-8 安全截到 384 字节 + `...(truncated)`）, `queries_planned`, `queries_processed`, `requests_emitted`（实际 transport 请求记录数）。kind 包括 `empty_transcript`/`transcript_too_large`/`invalid_confidence`/`invalid_sequence`/`invalid_utterance`（VoiceGate/硬限）、`transcript_file_not_found`/`transcript_file_unavailable`/`transcript_file_not_regular`/`transcript_file_open_failed`/`transcript_file_read_failed`/`transcript_file_not_utf8`（文件读取）、`config_io`/`config_invalid`/`unsupported_config`/`unsupported_managed_trigger`/`trigger_registration_refused`/`grant_refused`/`host_startup`/`scene_unobserved`、`voice_rejected`/`voice_ack_not_accepted`、`voice_ack_mismatch`/`request_not_emitted`/`request_timeout`/`unexpected_requests`/`request_route_mismatch`/`request_payload_mismatch`/`request_count_mismatch`/`rounds_not_settled`/`output_io` 等。transcript 文件错误 typed/stderr 固定文案不含路径/内容；typed/JSON也不含 transcript 原文。

## 5. 验证范围与已知边界
- 真实进程测试 `kernel/tests/voice_query_cli.rs`：`hr-host` 启动真实 binary，临时 config 由正式 HostConfig/TriggerConfig 序列化；保留 Phase127 argv 覆盖：valid（Unicode/引号/反斜杠、confidence、actual route+payload 核验与 summary）、duplicate（同 utterance 第二条迟到修订 no-op、仅一实际请求、无原文回显）、overlong（配置 max 4 bytes 将 12-byte 中文截成 3-byte 首字符并验证 actual payload truncated/original/bytes/hash；limit1 产生 empty_after_limit 时 exit4 零请求无 summary）、empty（gate 拒绝、不建 Host、零请求无 summary）、disabled（Host `voice_disabled` 零请求无 summary）、缺 inference right（Host `no_inference` 零请求无 summary）、model_routes 拒。Phase131 新增真实临时文件覆盖：`--transcript-file` Unicode/换行/引号/反斜杠 actual hashes；多个文件顺序配对 + 配置 `max_utterance_bytes` UTF-8 截断与原字节/截断摘要；文件 duplicate 同 id 零新请求；inline 与 file 混合顺序 pair + 同 pair 双源 usage exit2 无 Host；空文件真实 gate `empty_transcript` 零 Host；>1MiB 文件有界读取 `transcript_too_large` 零请求；缺失/目录/无效 UTF-8 typed、path/content-free、零请求；stdout/stderr 无路径无原文，文件只读不变。
- 这证明的是**可信本地 operator 明文 → Rust `VoiceGate::query` → 正式 Host voice lane → 正式 assembly/追加 → 实际 ScriptedTransport ModelRequest** 的离线链，以及上述精确 negative 不伪造成功。
- **不是**真实麦克风/ASR 识别质量、音频权限/consent capture、TTS、声卡、回环/跨进程 sidecar、真实供应商/HTTP、模型语义服从、多轮并发/RPM 排队/partial 更新的新端到端能力；这些仍按 `docs/VOICE.md` 的范围与未验证项。CLI 不新增任何语音识别或授权；RPM/slot/partial 等状态机保留在 Host 原实现，CLI 只在一次 order-preserving session 中调用它。
- **argv vs file 的真实隐私边界**：内联 transcript 与 `--transcript-file` 的路径都在 argv，可被本机进程列表/OS 审计可见；file 内容不在 argv但文件是 plaintext at rest，OS 权限/磁盘/备份/交换/审计日志/崩溃转储/进程内存不由 CLI 保护；CLI 不做加密/匿名化、脱敏/安全擦除，也不加文件锁或不可变快照。stdout 有意不回显 transcript/URL/payload/路径；error typed bounded 且 file 错误不含路径/内容；SHA-256 仅摘要，短文本可字典验证。序列多对时较早成功记录不撤回，但没有最终 summary 的退出仍为 exit4。
