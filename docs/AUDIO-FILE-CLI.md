# `hr-host audio-file`：本地 WAV 操作者诊断入口（Phase53）

`hr-host audio-file` 是正式 release `hr-host.exe` 的只读本地文件诊断子命令。它直接调用 public `hyperreactor_kernel::media::audio_stream::AudioFileStream`，真实增量读取用户给出的 WAV，并在 stdout 输出有界 JSON Lines。**它是 diagnostic decode-only：不是 ASR/转写、不是麦克风或实时硬件采集、不是 pacing/播放、不是全双工，也不是 Host/model request。** 不创建 Host、Trigger、adapter、浏览器、SQLite/archive、panel、事件 JSONL 或网络/model/provider 调用；不需要 `--config`，不使用 API key。
> Phase125 adds a separate explicit offline one-shot **formal request** mode: `hr-host audio-request --config ... --wav ... --trigger T1 --channel ... [--feed N] [--max-chunk-bytes N]` stages each real WAV chunk and emits only after an actual Host/scripted transport `ModelRequest` carries its canonical audio URL. `audio-file` below remains diagnostic decode-only; the two modes must not be conflated. See [AUDIO-FORMAL-REQUEST.md](AUDIO-FORMAL-REQUEST.md).


## 调用
```text
hr-host audio-file <path> [--max-chunk-bytes N]
```
- `<path>` 是操作者本机一个真实 RIFF/WAVE 文件路径，只读打开。stdout 不回显此路径、不输出 raw 样本、不输出 base64/data URL。
- `N` 可省略，默认 **16384** 原始字节；必须为整数并只出现一次。库层允许 **1..=65536**，且至少一个 `block_align`；0、>65536、低于帧大小、非整数/重复参数均由 typed错误或命令行错误拒绝。它是每 chunk 从 `data` 读取的 raw 字节上限，向下取整到whole interleaved frames；末块可以更小（whole-frame fractional tail）。它不能提高固定的整文件cap。
- 成功 exit0；输入/解码/配置bound/cap/输出增长限额错误 exit4；正常Host模式的旧退出码0–3不变。未知子命令参数或路径缺失为exit2并stderr usage，不启动Host。
- 示例：`hr-host audio-file D:\captures\local.wav --max-chunk-bytes 8192`

## stdout JSON Lines（每行一个独立JSON对象，UTF-8，flush）
所有记录有 `"schema":"hyperreactor.kernel.audio-file-diagnostic/1"`。成功时先是零或多个chunk记录，再是一条summary；失败时在已成功输出的records之后是一条error，**没有success summary**。不会输出巨大base64、audio URL、raw文件bytes或样本数组。

### chunk record
```json
{"schema":"hyperreactor.kernel.audio-file-diagnostic/1","event":"chunk","diagnostic_only":true,"index":0,"first_frame":0,"frames":2,"sample_rate":44100,"channels":2,"nominal_duration_us":45,"pcm_s16le_bytes":8,"pcm_s16le_sha256":"…64 lowercase hex…","canonical_wav_bytes":52,"canonical_wav_sha256":"…64 lowercase hex…"}
```
- `index` 从0顺序递增；`first_frame`为该chunk起始的整文件frame index；`frames`为该chunk实际整帧数。
- `sample_rate`/`channels`与原格式一致。`nominal_duration_us=floor(frames*1_000_000/sample_rate)`只是nominal metadata，**不表示已播放、经过墙钟时间、硬件时间戳或pacing**。
- `pcm_s16le_bytes`为规范化标识的signed16 LE交错样本字节数（`frames*channels*2`）；`pcm_s16le_sha256`为这些PCM样本bytes的SHA256。
- `canonical_wav_bytes`为该chunk独立合法classic tag1 PCM16 WAVE字节数（含RIFF/fmt/data container）；`canonical_wav_sha256`为整个canonical WAVE bytes的SHA256，不是PCM hash另一个名字。**stdout只给长度/摘要，不输出canonical bytes**；需要完整PCM/WAVE仍用库API `CapturedAudio::canonical_wav()/pcm_s16le()`或嵌入Host。
- 规范化/格式支持仍完全由既有`decode_wav`复用：classic PCM8/16/24/32、WAVE_FORMAT_EXTENSIBLE PCM（validbits保留、nonzero low padding typed拒）、classic/extensible有限归一到[-1,1]的IEEE float32量化。

### summary record（成功到EOF）
```json
{"schema":"hyperreactor.kernel.audio-file-diagnostic/1","event":"summary","diagnostic_only":true,"status":"ok","chunks":4,"frames":7,"total_frames":7,"sample_rate":44100,"channels":2,"chunk_bytes_bound":8,"max_frames_per_chunk":2,"file_bytes":98,"data_bytes":28,"bytes_read":88,"canonical_wav_bytes_total":204,"pcm_s16le_bytes_total":28,"end":"eof"}
```
`chunks`/`frames`为实际已成功输出总数，`total_frames`为声明且已全部读到的frame总数；成功时三者与声明一致。`chunk_bytes_bound`为CLI配置，`max_frames_per_chunk=floor(bound/block_align)`。`file_bytes`为请求文件的metadata长度；`data_bytes`为声明framed data raw字节数；`bytes_read`为`AudioFileStream`实际从磁盘读的字节（RIFF/chunk头、fmt payload、data chunks；未知chunk payload/pad和seek不计），所以有未知chunk时可小于`file_bytes`。`*_total`为各成功chunk canonical WAVE/PCM字节数之和。`end:"eof"`仅表示已发完全部声明frames且EOF幂等，不表示播放完或请求完成。

### error record（非零 exit4，stdout仍逐行JSON可解析）
```json
{"schema":"hyperreactor.kernel.audio-file-diagnostic/1","event":"error","diagnostic_only":true,"kind":"chunk_decode","typed":"ChunkDecode { chunk_index: 1, error: NonZeroPcmPadding { sample_index: 2, container_bits: 16, valid_bits: 12, raw_bits: 12289 } }","chunks_emitted":1,"frames_emitted":1}
```
- `kind`为有限枚举：`input`（库的`Input(AudioInputError)`：坏RIFF/格式/截断/raw或decoded caps等）、`invalid_chunk_bytes`、`chunk_bound_below_frame`、`format_chunk_too_large`、`truncated_stream_data`、`chunk_decode`、`decoded_frame_mismatch`，或CLI输出限额 `output_limit`。`typed`保留库返回的typed Debug（sample-indexed错误为global interleaved index）并做UTF-8安全截断以限制输出长度；截断标记`...(truncated)`。
- `chunks_emitted`/`frames_emitted`是该次失败前已成功输出的进度。输入打开失败或`output_limit`时为0。
- stderr另有一行`hr-host: audio-file: <typed>`供人或shell诊断；stdout/stderr均不包含音频raw字节/base64或整文件内容。
- `input`错误可能在open（坏signature、RIFF size不符、unsupported、raw文件>16MiB、decoded预计>16MiB、configinvalid等）或midstream（底层文件缩短`truncated_stream_data`；NaN/Inf/float溢出/nonzero low padding→`chunk_decode`）。错误failclosed非零；midstream前已输出的chunk记录不撤回，不能当成整文件事务回滚。

## 资源与输出有界
- 总raw/decoded caps与库相同且不可由`--max-chunk-bytes`提高：raw整文件≤16MiB，声明framed data的规范化PCM16总量≤16MiB，均在open验证；格式chunk>4096B在读取payload前拒。每chunk raw≤64KiB、逐chunk临时内存受fmt+raw+wrapped+decoded约束，不缓冲全文件data。
- CLI额外硬限制**最多4096个成功chunk记录**。open后在读data前用`ceil(total_frames/max_frames_per_chunk)`预检：若配置会导致超过4096条，立即stdout一条`output_limit` error/exit4，**不先发部分chunk**。合法默认16KiB在16MiB上限下最坏PCM8 mono也有1024chunks，通常在限额内；极小`--max-chunk-bytes`对长文件会被有意拒绝。
- 输出最多4096条chunk+1条summary/error；chunk/summary为固定小字段，typed错误文本截到384 bytes再加标记。stdout逐行解析，无数组嵌套巨大payload。没有`--output`任意写文件或流式无限记录模式。

## 明确不宣称 / 仍缺
- 这是**operator diagnostic decode-only**，不是正式Host音频输入；没有`Host::stage_captured_audio`、ModelRequest、ASR/transcript、网络provider、mic/WASAPI/设备、实时采样时钟、underrun、播放节奏/backpressure、全双工、TTS。要送模型仍由嵌入Host使用PCM/extensible/float规范化与正式audio request路径（已在库/集成测试中存在，但本CLI未接Host）。
- 文件为操作者可信本地路径；不加文件锁/不可变快照/hash fixed snapshot。文件在拉取间同长度改写可影响后续chunks，缩短typed失败但已发records/已输出digests不撤回。不跟随URI/http或stdin管道，只接受单个本地path。
- 输出hash供诊断/对照，不等于归档证据签名、模型receipt或播放证明。未做perf基准/fuzz/全suite；实际process覆盖见`release-evidence/PHASE53-AUDIO-FILE-CLI/REPORT.md`（外部证据非库契约）。
