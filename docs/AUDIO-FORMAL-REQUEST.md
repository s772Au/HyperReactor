# `hr-host audio-request`：显式 offline one-shot 本地 WAV → 正式 staged Host request（Phase125）

`hr-host audio-request` 按块读取指定的本地 WAV 文件。默认要求目标独占频道。多个 Trigger 共用同一频道时，可以用 `--direct` 单独验证其中一个模型。两种模式都要等到 `ScriptedTransport` 收到含当前块 PCM16 WAVE 数据的正式 `ModelRequest` 才输出成功记录。整个过程离线运行，不访问麦克风、ASR 或外部模型。

例如，`T1` 和 `T2` 同时订阅 `speech`，`T3` 订阅 `*`。若 `T2` 的第 1 号输入块是音频，可以用下面的命令逐块验证 `T2`。省略 `--direct` 时，同一配置会在读取音频前收到 `channel_not_exclusive`。

```sh
hr-host audio-request --config host.json --wav sample.wav --trigger T2 --channel speech --feed 1 --direct
```

## 同频道的累计音频

嵌入应用可以使用 [`Host::try_deliver_prepared_model_text`](../kernel/src/host/model_text.rs)，将准备好的音频块交给指定的外部模型 Trigger。它只向目标申请一次准入，同名和通配订阅者不会因为这次投递而启动。`--direct` 使用同一接口，但每次只发送当前文件块。累计音频的合并仍由调用方负责。

记录采集时的实例句柄、配置版本、场景代次和时间。Host 在应用待处理的配置变更后检查这些信息和频道。未启动时返回 `None`，本次输入不会覆盖原有块，也不会排队重试。成功启动时返回的回执属于这一轮，仍需推进 Host 并检查回执结果。块按实例和版本暂存，后续轮次可能复用它。需要保持音频稳定时，让同一实例一次只处理一轮。

[累计输入示例](../kernel/examples/duplex_playback/latest.rs) 在模型忙时只保留最新的待发位置。即使没有新增采样，终稿也会替换同位置的中间稿。在仓库根目录运行以下命令可以查看回放结果。

```sh
cargo run --locked --offline --no-default-features --manifest-path kernel/Cargo.toml --example duplex_playback -- --latest
```

## 命令
```text
hr-host audio-request --config <host.json> --wav <local.wav> --trigger <T#> --channel <channel> [--feed N] [--max-chunk-bytes N] [--direct]
```
- `--config`、`--wav`、`--trigger`、`--channel`必填且各出现一次；`--help`打印一行usage exit0，缺参/未知arg/重复/非数字为exit2、stderr usage，不创建Host。
- `--trigger` 指定已配置的静态外部模型 Trigger。目标订阅必须精确等于 `--channel`，两种模式都拒绝事件频道 `*`，也不能选通配订阅者来接收具名频道。
- `--direct` 无参数，只能出现一次。它允许其他实例订阅同一频道或通配频道。未获准入、额度耗尽或目标退役时，命令停止，不会重试、改投其他实例或回退到广播。
- `--feed`默认1，是所选Trigger的`input.blocks`中配置为`kind:"audio"`的块位置/recipe feed id。CLI不会创建或改写Trigger/输入块；不存在的块立即typed拒。
- `--max-chunk-bytes`默认16384、库允许1..=65536且≥block_align；决定每块raw data读取上限并向下取整到whole frames，末块可更小。它不能提高固定caps。
- `audio-file <path>`保持只decode diagnostic、完全独立；`audio-request`才创建真实Host请求，但不能把前者或嵌入API测试说成CLI请求。

## 显式offline模式限制（配置仍由官方HostConfig::check验证）
- 配置文本由既有`HostConfig::check`在本次operator动作的真实monotonic初始instant验证；规则/权限错误像普通host一样拒绝，不绕过。为让one-shot范围可审计，额外拒绝以下配置（typed `unsupported_config`等，零请求exit4）：
  - `clock.start_us != 0`。时间线使用本模式新建的真实`MonotonicClock`从0起算的elapsed µs；配置绝对到期/额度按该时间线验证，避免不同start offset混淆。
  - `model`不是单个`kind:"script"`声明，或存在`model_routes`/HTTP模型。**本模式不读取或执行script.path脚本内容**；它用内置offline recording transport（见下）作为该声明route的实际transport。HTTP/key/网络路径在Host构建前被拒。
  - archive不是`ephemeral`/无path，即拒绝durable archive；`checkpoint.mode`必须`off`（拒绝durable checkpoint/recovery），`programs.managed`必须缺省（不启动托管/子进程部署），`voice.enabled`必须false（无语音/ASR）。
  - 任一planned Trigger `managed`为true。仅静态Trigger可登记。
- 模式不创建JSONL sink、panel、浏览器或外部device进程；设备使用in-process `RecordingDevice`（非用户配置adapter，也不声称捕获真实设备），model使用下面的offline transport，output `NullOutput`。`Host::try_new`默认ephemeral archive是真实私有SQLite临时文件（正常shutdown清理）；这是Host自身临时存储，不是durable用户archive，也没有ASR/transcript输出。
- 配置中的所有静态planned Triggers都走`Host::register_planned`登记；只有配置显式列出的`root_grants`才在所有holder/target已登记后逐条调用`Host::allow_root`（失败即停）。不新增/升级/合成无权grant，不修改原配置权限；平时host循环的自动renew/管理作用不在这里伪造。

## 每chunk：真实时间、正式stage、firing、实际请求证明
1. `AudioFileStream::open`先验证真实本地WAV与固定caps：raw整文件≤16MiB、规范化PCM16总量≤16MiB、fmt≤4096、格式/帧对齐等。预先计算planned chunks；CLI额外硬限制**最多64次正式请求**，超过即`RequestLimit`、exit4、零Host请求。
2. 每块在准备输入前读取 `captured_us=clock.now_us()`，投递时间取 `delivered_at_us=clock.now_us().max(captured_us)`。两者都是宿主单调时钟的微秒读数。`nominal_duration_us` 仅由帧数和采样率计算，音频文件不控制投递节奏。
3. 写入按 Handle、配置版本和当前场景隔离。即使其他 Trigger 使用相同的 `feed` 编号，它们的暂存内容也保持原样。宿主核对本块的 `PreparedSample::Audio` 和规范化数据。目标已退役时返回 `target_unavailable`，若没有任何活跃实例则返回 `stage_refused`，均不会继续投递。
4. 默认使用 `Host::stage_captured_audio_for` 暂存，再由 `Host::deliver` 启动唯一一轮。`--direct` 将句柄、配置版本、具名频道与准备好的块一起交给 Host，准入后才安装输入。两条路径都执行正式的权限、额度、请求组装与缓存检查。
5. 内置`OfflineRecordingTransport`包装既有`ScriptedTransport`，显式声明`ModelCapabilities::all()`（text/image/video/**audio**），每次只回一个`TransportEvent::Completed`，不产生tool call。它记录实际收到的`ModelRequest`（真实Host经过正式assembly后的请求），无HTTP/provider SDK/key/网络。CLI反复有界`host.step(clock.now_us())`直到真实transport请求数恰增1且rounds/llm_rounds结清；超时、没有请求、多个请求或route不匹配都是typed非零，绝不发success summary。
6. 只有实际transport请求记录已被观察到，CLI才从该请求最后input item的content中抽取`type=="input_audio"`的`audio_url`，要求**恰1个且字符串完全等于chunk.data_url()**。然后才stdout `formal_request`记录；每条含的是摘要/长度，不含该URL/base64/raw样本。因此stdout成功行是实际正式请求的内部核验后ack，不是仅“已读文件”。
7. 失败时保留已输出的 `formal_request` 行，退出码为 4，没有成功汇总。错误行的 `chunks_emitted` 只计已核验并输出的音频块，`requests_emitted` 统计传输层实际收到的全部请求。例如启动时另一个定时 Trigger 先发出文本请求，命令会报告 `unexpected_requests`，此时可能已有一次请求，成功的音频块仍为零。选择定向投递不会暂停其他定时任务。

## stdout JSON Lines契约：schema `hyperreactor.kernel.audio-file-formal-request/1`

仅 `--direct` 的 `formal_request` 和 `summary` 增加 `"delivery":"direct"`。`formal_request` 还带有本次 Host 内的轮次编号 `round`。命令核对回执是否来自选定实例，并要求该轮已提交。内置脚本仅返回完成事件，没有文本也能确认提交。若回执未能确认，命令返回 `unconfirmed_round`，不为该块输出成功行。
### formal_request（每真实正式transport请求恰一条）
```json
{"schema":"hyperreactor.kernel.audio-file-formal-request/1","event":"formal_request","mode":"offline_operator_one_shot","offline_scripted":true,"diagnostic_only":false,"target_trigger":"T1","channel":"wav-in","feed":1,"chunk_index":0,"first_frame":0,"frames":2,"sample_rate":44100,"channels":2,"captured_us":12345,"delivered_at_us":12400,"nominal_duration_us":45,"request_index":0,"requests_so_far":1,"provider":"offline-audio","model":"scripted-audio","audio_input_count":1,"request_audio_url_bytes":396,"request_audio_url_sha256":"…","canonical_wav_bytes":52,"canonical_wav_sha256":"…","pcm_s16le_bytes":8,"pcm_s16le_sha256":"…"}
```
- `captured_us`是stage前真实MonotonicClock读数；`delivered_at_us>=captured_us`是deliver用读数；成功chunks按序处理，下一块time不早于上一deliver。示例数字仅示意。
- `request_index`0递增；`requests_so_far`为包括本请求的实际记录数；`provider`/`model`从实际ModelRequest取并核对配置script声明。`audio_input_count==1`。
- `request_audio_url_sha256`为实际已验证等于chunk data URL的UTF-8字符串SHA256；`request_audio_url_bytes`为URL字节数（仅长度/hash，不stdout URL）。`canonical_wav_sha256`为canonical tag1 PCM16 WAVE bytes SHA256，`pcm_s16le_sha256`为交错PCM样本bytes SHA256，域不同。
### summary（仅全部planned chunks各自真实请求成功后）
`event:"summary"`, `mode:"offline_operator_one_shot"`, `offline_scripted:true`, `diagnostic_only:false`, `status:"ok"`, `end:"eof"`, `target_trigger`, `channel`, `feed`, `chunks`, `requests`（实际transport记录总数）, `host_model_requests`, `host_model_rounds`, `frames`, `total_frames`, `sample_rate`, `channels`, `chunk_bytes_bound`, `max_frames_per_chunk`, `max_chunks:64`, `file_bytes`, `data_bytes`, `bytes_read`, `canonical_wav_bytes_total`, `pcm_s16le_bytes_total`。`clock`, `captured_us_semantics`, `transport`, `audio_history_or_transcript:false`明示时间和能力边界。
### error（typed、stdout逐行JSON可解析、stderr人读、exit4；无success summary）
`event:"error"`, `mode`, `offline_scripted`, `diagnostic_only:false`, `kind`, `typed`, `chunks_emitted`, `requests_emitted`。kind有限值包括：`config_io`/`config_invalid`/`unsupported_config`/`trigger_not_configured`/`trigger_channel_mismatch`/`channel_not_exclusive`/`feed_not_configured_audio`/`trigger_not_external`/`not_model_trigger`/`host_startup`/`trigger_registration_refused`/`grant_refused`/`scene_unobserved`/`audio_input`/`request_limit`/`stage_refused`/`target_unavailable`/`stage_mismatch`/`delivery_refused`/`request_not_emitted`/`request_timeout`/`unexpected_requests`/`request_route_mismatch`/`request_audio_mismatch`/`output_io`等。typed UTF-8安全截到384B+截断标记；不记录raw样本/base64/data URL内容。

## 权限、准入/限额和仍缺的能力
- **真实不足权限**：`rights`缺少`fire`等由官方`HostConfig::check`拒绝，CLI stdout typed `config_invalid`含`a Trigger needs fire`、零Host请求、exit4；即使权限能登记，`Host::deliver`/admission拒绝返回非零，绝不伪造。无新增授权绕过。
- **配置firing上限实际生效**：真实process `limits.max_fires=1`对4-chunks WAV：第一块真实stage→deliver→transport ModelRequest成功并输出一条formal_request；第二块前目标已不再live/stageable，typed `target_unavailable`，exit4，`chunks_emitted=1`,`requests_emitted=1`，没有第二请求/success summary。一般模型RPM准入预算已有真实process回归：配置`kernel.admission`为`base_rpm=hard_rpm=1`时，首块成功后第二块在派发前收到typed `delivery_refused`（含`per-minute quota spent`、`chunks_emitted=1`/`requests_emitted=1`、无第二请求/无success summary）；模型token预算已有真实process回归：配置`budget.model`为极小上下文（`context=8`、`max_output=4`、`default_output=4`）时首块在派发前因`OverBudget`结束，typed `request_not_emitted`（含`round ended without a transport dispatch`与`OverBudget`、`chunks_emitted=0`/`requests_emitted=0`、零`formal_request`/无success summary）；缓存命中、运行中动态撤权仍没有专门CLI交互测试；Host的原预算/撤权/缓存机制未被替代，但本模式每块要求观察真实transport dispatch：若Host因任一预算/授权/缓存原因不dispatch，则typed非零（例如`delivery_refused`/`request_not_emitted`），不会把无dispatch或缓存命中伪称本次新请求。运行中撤权需既有嵌入Host API，CLI未新增revoke命令；应用内真实`max_fires`retire与静态fire权限拒绝已实测。
- **不是正式provider验证**：只到真实Host正式assembly/transport边界，transport是内置offline Completed mock。没有真实HTTP/付费provider、模型文本/usage/tool动作、ASR/转写/历史保存/播放、mic/WASAPI/声卡、pacing/全双工或长期daemon。
- **限制**：固定raw/decoded16MiB与≤64请求上限，长文件/极小bound会`RequestLimit`或route/预算拒绝。仅可信本地单path，无文件锁/不可变快照，文件拉取间改写可影响后续内容；已成功请求记录不撤回。仅单脚本route、静态Triggers、ephemeral archive/无checkpoint/managed/voice。typed长文本可能截断（库完整错误仍由API可得）。未跑全suite/clippy/fuzz/perf/真实provider。
- 具体真实process证据、commit/hashes和剩余blockers见`release-evidence/PHASE125-AUDIO-FORMAL-REQUEST/REPORT.md`（外部证据非库契约）。
