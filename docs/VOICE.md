# 语音控制面（P03 / G-08）

本地可信语音前端把识别结果交给宿主时，有三种语义：一次 **Query**（把 bounded transcript 作为数据发给声明的 voice 外部通道的实际模型轮次）、一次 **Redirect**（只取消指定的、尚未提交的 voice 来源请求）和本地确定性的 **Stop**（不依赖模型、不等模型、不让新动作越过停止点）。真实麦克风/ASR 和任何 HTTP/回环端点都不在本任务的实现范围内；这里交付的是 Rust API、宿主状态机和测试。另有 Phase127/131/132/133 的显式 offline operator transcript CLI `hr-host voice-query`（只把本机操作者显式给出的 argv 内联文本、`--transcript-file <path>` 本地明文文件或 literal `--transcript-file -` stdin 当可信本地 transcript，经真实 `VoiceGate::query`/正式 Host voice lane 到内置 `ScriptedTransport`，不是 ASR/mic 后端；file/stdin读取有界且错误不回显路径/内容，但文件本身仍是 at-rest 明文，stdin上游管道/源文件/OS内存/日志/审计不在CLI控制，不是加密/匿名化；stdin默认30s/可选`--stdin-timeout-ms` 1..=600000 wall-clock读取预算，超时typed `transcript_stdin_timeout` zeroHost，helper仅CLI进程退出清理非协作取消，非严格实时/no-hang），契约见 [VOICE-QUERY-CLI.md](VOICE-QUERY-CLI.md)。详见本文末尾的“范围与未验证项”。

## 1. 信任边界与构造

```rust
use hyperreactor_kernel::voice::{VoiceGate, VoiceKind};

let gate = VoiceGate::local(); // 可信本地 gate/embedder 进程内构造
let q = gate.query(/*seq*/ 1, /*utterance_id*/ 100, "打开设置", Some(0.92), now_us)?;
let r = gate.redirect(2, 101, &[100], now_us)?;
let s = gate.stop(3, 102, Some("local safety"), now_us)?;
match q.kind() { VoiceKind::Query => {}, _ => unreachable!() }
# Ok::<(), hyperreactor_kernel::voice::VoiceError>(())
```

- `VoiceIndication` 的字段是私有的，只能经 `VoiceGate` 的 `query / query_final / redirect / stop` 构造；没有 `Deserialize`、`From<Value>` 或 JSON 解析入口。`query_final` 与 `query` 参数和校验相同（seq/utterance_id/非空文本/confidence/1 MiB硬限），但带私有 final 标记，只能通过 `VoiceIndication::is_final()` 读出；`query` 永远非final，Redirect/Stop 永不为final。final 是可信本地语音前端对“这是该 utterance 的最终修订”的显式声明，不是权限/模型指令，不自动检测语音结束或切分 utterance。模型回复、页面事件、设备回执、SQL 行、signal payload 都只是文本/JSON 数据，不能构造出 `VoiceKind::Stop`，也不能调用宿主或句柄的 Rust API。
- `VoiceGate` 是给可信本地语音前端/嵌入者的 capability 对象，不是网络协议类型。只有把语音前端本身放在可信边界内，这个保证才成立；不要把页面或模型提供的字符串直接交给 Rust 调用方。
- 每个指示带严格递增的正 `seq`（由本地 gate 赋号）。宿主对同一 Host 实例要求 `seq > last_seq`；重放、乱序、0 都返回 `Rejected{reason:"sequence_replay"|"invalid_sequence"}`，不触碰队列/轮次。被 payload 校验拒绝的 seq 也已消耗（TTL 过期的 direct 输入是明确例外，见下条：不耗 seq）；`voice.enabled=false` 时完全不进入状态机。
- 可选有效性：可信 gate 构造的 `VoiceIndication` 可用 `with_valid_until_us(valid_until_us)` 附加绝对 host-monotonic 微秒截止（`valid_until_us()` 读取；默认 `None` = 旧无 TTL 语义）。窗口半开：`now < valid_until_us` 有效，`now >= valid_until_us` 为 stale。`Host::voice_indication` 在 `voice.enabled` 后、`check_sequence` 前检查 direct 输入：过期 Query/Redirect/Stop 一律 `Rejected("stale_event")`，不耗 seq、不建/改队列、不派发请求、不 estop、不取消 Redirect 目标，只记 `voice.rejected{..., reason:"stale_event", kind:"rejected"}`。这是“TTL 先于 seq”的明确例外（过期输入不报 `sequence_replay`）；`None` 输入的既有 seq/payload 规则不变。跨线程 `VoiceControlHandle` 的 Stop 原子闩锁/`request_stop()` 不经过此检查（见 §5/§8）；邮箱里的 Query/Redirect 在宿主消费时检查。
- `utterance_id` 为正整数，是语音请求的稳定身份；`Redirect.supersedes` 引用这些 `utterance_id`。
- `confidence` 可选，给出时必须是有限 `0.0..=1.0`；只随 payload 作为数据，不授予任何权限。
- `at_us` 是本地语音事件的时间戳，仅作为数据随 payload 下发，不改变宿主 `now`/调度时钟。

## 2. 宿主配置 `voice`

`HostConfig.voice` 是宿主策略，不是 Trigger 的可编辑字段；模型或 trigger 配置的 self-edit 不能修改它。默认关闭，不改变既有 `kernel.admission.voice_rpm / voice_slots / voice_*` 预留语义。

| 字段 | 缺省 | 约束 | 含义 |
|---|---|---|---|
| `voice.enabled` | `false` | bool | 关闭时 Query/Redirect/Stop 全部被拒绝，**无事件、无请求、不 estop**（包括跨线程句柄的 Stop 闩锁也会被忽略并清除） |
| `voice.channel` | `"voice"` | 非空白、≤128 字节 | 保留给语音 Query 的外部通道名；必须与唯一 `rpm_class=voice` 模型 Trigger 的 `source.external.channel` 一致，或后者为 `*` / 空通配订阅 |
| `voice.max_pending` | `8` | 1..=1024 | 尚未准入的 Query utterance 有界等待队列长度；新 utterance 满时明确拒绝 `queue_full`，不挤占普通槽 |
| `voice.max_utterance_bytes` | `8192` | 1..=1048576 | 送进模型请求的 transcript 原始字节上限；超长按 UTF-8 字符边界截断并保留可解释信息 |

配置解析仍是 `HostConfig::from_json_str / resolve / check`；非法字段路径为 `voice.enabled`、`voice.channel`、`voice.max_pending`、`voice.max_utterance_bytes`。字段表在 `docs/CONFIG.md`。

## 3. 发言准入（Query）

`Host::voice_indication(&mut self, indication, now) -> VoiceAck` 是正式宿主 API。

**前置条件（任一不满足都不发模型请求，也不改变其他 Trigger 的额度）：**

1. `HostConfig.voice.enabled` 为 true；否则 `Rejected("voice_disabled")`，无事件。
2. `indication.kind()==Query` 时宿主未 estop；否则 `Rejected("estopped")`。
3. 内核存在唯一、活的 voice binding：`Kernel::voice_binding()` 指向的 Trigger 必须仍有配置，且
   - 管理 Ring 为 `reactor`（`wrong_ring` 拒绝；supervisor/system 上的 voice class 不被此入口使用）；
   - `target.kind=llm`（`not_a_model_trigger` / `wrong_source`）；
   - `source.kind=external`，且 `source.external.channel` 与 `voice.channel` 一致，或其为 `*`/空通配订阅；其他值 `wrong_channel`；
   - 当前权限同时含 `fire`、`inference`、`commit`（分别 `no_fire` / `no_inference` / `no_commit`）；不因语音自动扩权。缺省 `triggers[].rights` 只有 fire/renew/commit，因此 voice Trigger 必须显式授予 `inference`。
4. 准入仍走既有 kernel voice lane（`rpm_class=voice` 及 `admission.voice_rpm / voice_slots`）。普通并发槽全满时 voice 预留槽仍能启动；语音槽或语音 RPM 满时 Query 进入本队列等待，不占普通流量额度，也不会偷普通槽。
5. `capture.change.voice_query_anchor` 默认关闭。开启后，Query 获准启动时会向已有的 [frame_change 监听器](CHANGE.md) 请求一次锚点采样。排队期间、重复提交、拒绝和派发前取消都不会触发。监听器能观察锚点时机，各自需要 VIEW 和 CAPTURE，并独立消耗轮次与配额。宿主不向它们转发 transcript、发言 ID 或语音权限。多个请求可合并，采样也可使用当前场景已在途的帧。

**结果与队列：**

- `Accepted`：轮次已由 `Kernel::deliver_external_to` 针对唯一 voice owner 生成并通过 `dispatch_turn` 启动；`ack.round` 给出 RoundId。voice 预留槽满/RPM 满时返回 `Queued{reason:"voice_slots"|"voice_rpm"|..., queue_len}`。
- 接收者自身的 `schedule.max_inflight` 已满时，即使还有全局语音槽，新的 Query 也会以 `inflight_cap` 排队。等待期间可以把片段更新到终稿，不重复计费。短暂暂停不会撤回已排队的输入。容量释放时重新核验，仍暂停则以 `owner_not_fireable` 拒绝。接收者换代或失去必要权限时停止等待。
- 若上一 voice 轮次已离开流式阶段但仍在 `Draining`/`Committing`（例如等待设备回执或异步归档提交），下一个 pending Query 会等到该轮提交/结束后的下一步再启动（此时 ack 可为 `Queued{reason:"voice_commit_pending"}`），避免用陈旧分支基点启动后继轮次；这只是等待，不占新额度。
- `max_pending` 只计算尚未被准入的 utterance。队列满后的新 utterance 返回 `Rejected("queue_full")`；重复 `utterance_id` 或 partial 修订不占新槽。
- **排队期间换绑。** 宿主把已进入待发队列的转写绑定到当时接收 Trigger 的完整 `Handle`，包括代次。处理新 Query、修订或重试前，若语音通道已解绑或接收者改变，宿主为旧队列中的每条话语发出一次 `voice.rejected`，原因是 `voice_owner_changed`（按下一段先做 TTL sweep：已过期项记 `stale_event`/`expired`，剩余项才记 `voice_owner_changed`）。事件不含转写正文。原有去重和终稿标记仍然有效，新接收者可以接收新话语。同一接收者的正常配置更新仍需通过派发时的权限检查。跨线程邮箱中尚未由宿主处理的输入在处理时确定接收者。
- **pending TTL（可选 `valid_until_us`）**：可信 `gate.query`/`query_final` 可带可选绝对截止，接受为 pending 时存入 `PendingVoice.valid_until_us`。pending 的每次合法修订（`Updated`/`Finalized`）按 last-revision-wins 写入新值：`Some` 刷新 deadline，`None` 清除（旧式 gate 调用=无 TTL）；恰好旧 deadline 的 fresh revision 在 sweep 前先刷新并继续存活。真正准入（`deliver_external_to`/`take_pending`）前，以及 direct Query 的新 utterance 入队前（先 sweep 再 `max_pending` 检查）与 `voice_service_pending`/`voice_service_front` 都按 `now >= valid_until_us` 半开判定：过期项被移除，不派发模型请求、不耗新 seq，发 `voice.rejected{seq, utterance_id, reason:"stale_event", kind:"expired"}`（不含 transcript）；过期槽可由新 Query 回收，后面的有效 pending 继续。过期不改 `known`/`finalized`/`last_seq`：过期 final 的 closure 保留，late final 仍按既有规则 `utterance_finalized` 且不派发；过期对象自身重放由 direct TTL 拒为 `stale_event`。`next_wake_us` 会 offer 最早的 pending deadline（已有过期项时即使 retry 被挡也 offer `now+1`）。direct `voice_query` 先 sweep 再处理换绑，因此过期 pending 记 `stale_event`/`expired` 而非被 `voice_owner_changed` 一并清掉；本次修订目标若仍 pending 会保留给更新刷新（若同时换绑，该剩余项再按 `voice_owner_changed` 拒绝）。行为与 prototype mirror 的 `valid_until_us` guard 对齐；`None`/`valid_until_us<=now` 的 direct 规则见 §1。
- 等待按 FIFO；释放 voice 槽（`admission_release_epoch` 前进）或真实退款时刻到达后，宿主在下一步/下一次 drive 的服务点重试。等待中的 Query 不是普通调度事件，不消耗普通配额；同一 pending utterance 不会因重复轮询而变成多个轮次。
- **partial / 合并**：同一 `utterance_id` 的后续**非final** Query 在它仍 pending（voice 槽/RPM 满而尚未准入）时只替换待发文本（用新 `seq`、可选更新 confidence、`at_us`），返回 `Updated`，**不再触发**第二个轮次；等到真正准入时使用最后一次文本。首个 Query 若立即获准，则它已成为真实轮次，之后的同 id 修订返回 `Duplicate`，不进入/修改已发出的请求，也不会重触发。
- **显式 final（Phase142）**：`gate.query_final(seq, utterance_id, text, confidence, at_us)` 是唯一的 final 标记构造（`is_final()==true`），参数/校验与 query 相同，final revision 携最终待发文本/confidence。语义冻结如下：
  - 对**仍 pending** 的已有的 `utterance_id`：校验通过后替换 pending text/confidence/at_us/stored seq（同一次最终修订），关闭该 utterance，返回 `VoiceAckKind::Finalized`（不再返回 Updated；不发第二个轮次/不绕过准入，pending 仍在原队列，随后按正常 FIFO/voice_rpm/voice_slots 准入）。事件为 `voice.query.finalized`（替代该修订的 `voice.query.updated`），不含 transcript。
  - 作为**新 utterance**：若立即获准返回原有 `Accepted + round`；若需等待（voice_slots/voice_rpm/voice_commit_pending/前面有 pending 等）返回原有 `Queued + reason`；这两者都记录该 id 的 final closure（ack kind 不变，并 emit `voice.query.finalized`，`ack_kind` data 为 accepted/queued）。新 final 若被拒（如 `queue_full`/`no_fire`/准入拒绝）**不**记录 closure。
  - **late revision after final**：closure 建立后，同 `utterance_id` 的任何后续 Query/query_final（无论 pended、已派发或已 Redirected）均返回 `VoiceAckKind::Rejected`、`reason = Some("utterance_finalized")`；不修改 pending text/confidence/at_us/stored seq、不改已发请求、不重启/不复活、不发新请求/事件动作；仅已有的 `voice.rejected` 观测事件和 ack。该迟到指示仍消耗本次输入的全局 `seq`（现有 `check_sequence` 先于 payload 与状态判断，变成 Rejected 的 seq 不回收），但 pending stored seq 保持 final 修订时的值。
  - final 对**已派发、已 Redirect 或其它 known 非pending** id：是普通 `Duplicate`（无 `voice.query.finalized`、无 retroactive closure、不修改已发请求）；之后同 id 非final Query 仍 Duplicate。未知 id 正常按新 utterance 处理；Stop 后的 Query 仍先被 `estopped` 拒绝。
  - **bounded**：finalized id 标记是 `known` 去重历史的子集，随其上限 `max(32, 8*max_pending)`（最多4096）一起淘汰；淘汰后的 id 不再保证 final 拒绝（同 dedupe caveat）；不持久化、新 Host 不恢复。
  - final 不会自动触发准入/模型层打断/自动 Redirect/ASR；Stop/Redirect/max_pending/rpm/voice slots 对非final与其余路径语义保持。
  - **边界顺序（Phase143 测试 pin）**：新 final 被 `queue_full` 或 owner 在活跃轮次中被撤销 `fire` 后的 `no_fire` 拒绝时不记录 closure（之后同 id 仍可按 known/non-final 规则处理，不会被误标 utterance_finalized）。已 finalized id 的迟到指示仍先经过 `check_sequence`：相同/更旧 seq 返回 `Rejected("sequence_replay")`；合法更新的 seq 才返回 `Rejected("utterance_finalized")` 并消耗该全局 input seq（复用该 seq 给别的 id 会 `sequence_replay`，pending stored seq 保持 final 值）。Stop 后既有 `estopped` 优先：late Query/query_final 返回 `Rejected("estopped")`；`voice_clear_state` 的 `clear_pending` 只清 pending，finalized/known 标记保留且 closure 观测不撤回，无新请求/不复活。Redirect 已 finalized 的 pending id 后，late revision 仍 `Rejected("utterance_finalized")`。known 历史恰好等于上限时 finalized id 仍拒绝；新增第 `known_limit+1` 个 known id 时才淘汰最旧 nonpending id（连同 finalized 标记）。
  - **队列中的文本长度**。为兼容 Phase143，新 Query 或新终稿首次排在其他发言之后时，默认回执和对应的 `voice.queued` 事件仍报告两个零字节数和 `truncated=false`。这组占位值不能用来判断文本是否完整。需要实际长度的调用方可在 `query` 或 `query_final` 成功后对该条指示调用 `.with_exact_queue_bounds()`，再交给 Host 或跨线程邮箱。此时 `text_bytes`（事件中为 `bytes`）给出保留的 UTF-8 字节数，`original_bytes` 给出原长度，`truncated` 表示是否截断。选项只影响这次报告。它不会改变排队顺序、准入、模型输入或终稿关闭规则。`voice.query.finalized` 始终报告实际长度。
- 同 `utterance_id` 已经派发、已 supersede 或在有界去重历史内且未 finalized 的重复 Query 返回 `Duplicate`，无新请求；已 finalized 的 late revision 按上面的 `Rejected("utterance_finalized")`。去重历史有界（约 `max(32, 8*max_pending)`，最多 4096 个 id）；极久远的 id 不保证永久幂等，生产应使用单调/不复用的 utterance_id。
- 空/仅空白 transcript 由 gate 拒绝；首条 Query 缺文本为 `missing_transcript`。长度按原始 UTF-8 字节计算；超限截断到 `max_utterance_bytes` 字符边界，ack/事件给 `text_bytes`、`original_bytes`、`truncated`。若配置上限小到截断后为空（如上限 1 字节而首字符是 3 字节汉字），返回 `Rejected("empty_after_limit")`，不派发空请求。gate 另设 1 MiB 的硬性构造上限 `transcript_too_large`。
- 关闭/无 owner/错 ring/错通道/无 inference 等负例都保证 `transport.requests()==0`（测试覆盖）。

**transcript 如何进入真实轮次：**

- 承载通道仍是该 voice owner 的 External 模型轮次：`deliver_external_to` 只对 owner 投递这一个 channel event，订阅同 channel 的其他 Trigger 不被启动，也不会被记一次准入拒绝。
- 请求仍按既定 Trigger/assembly 规则生成；此外宿主在该轮次的出站模型请求 `input` 末尾追加一个普通 user `input_text` item，其内容是一个紧凑 JSON 数据值：

```json
{"voice_query":{"utterance_id":100,"seq":1,"text":"打开设置","at_us":10000000,"truncated":false,"original_bytes":12,"confidence":0.92}}
```

- `text` 已被 JSON 转义，始终是数据；宿主从不把 transcript 当 intent、tool call、权限、trigger 配置或 Stop 解析。它不携带任何 rights，不能改变权限/准入/触发；模型即便被文本提示诱导，也仍要经既有内核动作权限和策略检查，不能伪造 `VoiceIndication`。
- 该 payload 只进入这一个出站请求，不写入 commit suffix、归档/history、事件总线、日志持久化或磁盘；其中事件只含 id/字节数/是否截断。重启新 Host 不会恢复旧请求或旧 transcript。
- 轮次完成按既有模型轮次/提交/取消/设备回执路径；语音不改变它们的语义。

## 4. Redirect：只取消点名的 voice 来源未提交轮次

`gate.redirect(seq, utterance_id, &[target_utterance_ids], at_us)`；`supersedes` 是此前 Query 的 `utterance_id` 列表，非空且 ≤64 项（gate 校验）。`Host::voice_indication(Redirect)`：

- 输入 ids 去重并保持顺序。
- 若 id 在未准入 pending 队列：从队列移除，计入 ack `superseded`；若它是当前队首等待，清掉等待记账。已知 id 保持去重状态，之后同 id 的 Query 是 `Duplicate`，不能再次触发；若该 id 在 Redirect 前已被 final 关闭，则 Redirect 移除 pending 后 late Query 仍因 finalized 标记返回 `Rejected("utterance_finalized")`（Redirect 本身不创建 closure，也不会回溯 finalize 已派发 known id）。
- 若 id 是仍活着的 voice-origin 模型轮次且尚未结束：只对该轮调用既有 `llm::cancel_round(..., "voice_redirect", now)`；若轮次处在尚未进入 llm_rounds 的准备阶段（例如归档写等待），则对该 id 走 `fail_round("voice_redirect")`。轮次通过既有取消路径结束：已派发效果按既有规则至多一次（开始过的为 unknown，不再重放），未开始的排队动作被撤回；产生既有 `round.aborted{reason:"voice_redirect"}`，绝不产生该轮的 `round.committed`。迟到的模型回复不会复活/重放。
- 已被取消、已完成/已提交、未知、重复出现的 id，以及别的 Trigger 的 RoundId/非 voice 轮次、其他来源动作：全部无效果，只列入 ack `ignored`。宿主只在自己的 `voice_rounds` 映射和带 voice payload 标记的轮次上取消，绝不按调用者给的裸 RoundId 取消普通轮次；没有“越权取消其他 Trigger”的路径。
- 一个 Redirect 混合有效和无效 id 时，逐个处理有效项，无效项仅忽略；不产生新的模型请求。`voice.redirected` 事件记录 `superseded / ignored / cancelled_rounds`，不含 transcript。
- **自动定向后续发言未实现**：`Redirect` 类型只有 `supersedes`，没有新文本或自动生成 Query 的字段；第一版语义纯粹是取消/失效指定 voice 请求，由可信前端之后自行提交一个新的 Query（新 `utterance_id`）。不要把它当作“改指令后自动重跑”。

## 5. Stop：本地确定性紧停

`VoiceGate::stop(seq, utterance_id, reason: Option<&str>, at_us)`。`reason` 只是本地备注（≤256 字节），不改变 estop 原因码。

- **不需要模型权限**：一旦 `voice.enabled=true`，Stop 分支在 sequence 校验后立即处理，不检查 voice owner 是否存在、Ring、channel、inference/fire/commit，不排队 admission，不等 LLM/程序/设备回执，不发送任何模型请求。仍要求单调序号，防止旧 Stop 重放。direct `Host::voice_indication(Stop, now)` 若带过期 `valid_until_us`，在 sequence 校验前即按 §1 返回 `Rejected("stale_event")`，不 estop、不耗 seq；跨线程 Stop 闩锁/`request_stop()` 没有 host clock，不做 TTL 检查，仍是即时停机。
- 直接 `Host::voice_indication(Stop, now)` 同步调用既有 estop 路径（原因码固定 `"voice_stop"`）。跨线程句柄的 Stop 先置原子闩锁；宿主在 `step`/`deliver`/`drive` 一开始先消费，模型中（llm start 的 refesh/assembly 前后）、预卷 plan/poll、runner、最终 `dispatch_effects` 前再检查同一原子标志；一旦置位立即 `estop_with_source("voice_stop", "voice")` 并跳过后续新工作/动作派发。结果：已在途的模型请求被取消；未派发动作在到达设备前被撤回；已经到达设备的动作仍遵循原有“至多一次/开始后 unknown”语义，不重放。
- Stop 共用既有 `Host::estop`：清视图/候选/预卷/排队程序与待准入；`llm::cancel_all` / `macro_host::cancel_all` / `bridge.estop`；取消 runner、释放/撤回 held inputs、发设备 estop；每轮既有终态只结算一次。之后 Host 为持续 estopped，只结算余下回执；队列、映射和 pending voice payload 全部清除。
- 持久模式下，进入 `Host::step` 时已经到达的 Stop 优先于预写。等待写盘期间到达的 Stop 会在新模型请求、程序启动和设备提交前再次检查。模型请求预写失败时，宿主归还尚未发送的 Turn 及其并发名额。
- 设备桥在命中测试和审批回调返回后重新读取 Stop 标志。若此时已收到 Stop，本次动作记为拒绝，不生成设备票据。检查无法中断正在执行的同步回调或文件写入。已越过最后检查点的提交仍须按设备回执结算，不能推断动作已回滚。
- 事件：既有 `EventKind::Estop`，`data.reason="voice_stop"`、`data.source="voice"`（由 voice 发起的第一次停止）；仅 voice 发出时额外发 `voice.stopped` 观测事件。`Host::estop(reason)` 的其他调用方（panel/adapter/公开 API）仍生成 `source:"host"`，原 semantics 不变。
- **幂等、多来源只结算一次**：同一轮在 voice Stop 后再次 Stop，或 adapter/panel 先 `estop`，Host 的 `estopped` 早退保护保证只有一个 Estop 事件、一次设备 estop、每轮一个 `round.aborted`、零 `round.committed`。voice ack 区分 `Stopped`（本次由 voice 触发第一次）和 `AlreadyStopped`（宿主已停止）；多个并发 Stop 句柄请求在第一次之后无额外结算。停止后新的 Query/Redirect 被 `Rejected("estopped")`，不再发请求/事件动作。
- 跨线程 `VoiceControlHandle` 的 Stop 闩锁是 `AtomicBool`，不占非 Stop 邮箱容量；设置时也调用既有 `StopHandle::wake()` 唤醒 `Host::run` 的等待（设备泵/transport/面板共用同一 wake）。若进程长期不调用 `step/drive/deliver/run`，闩锁保留到下一次服务点，不会在别的线程触碰 `&mut Host`。

## 6. 跨线程 `VoiceControlHandle`

```rust
let control = host.voice_control_handle(); // Clone + Send; 不借用 Host
let gate = VoiceGate::local();
std::thread::spawn(move || {
    let ind = gate.stop(1, 1, Some("local safety"), now).unwrap();
    let _ = control.submit(ind);        // Stop → 原子闩锁 + wake
    // control.request_stop();          // 或直接请求
    // control.send(gate.query(...).unwrap()) // Query/Redirect → 有界邮箱
});
host.run(); // 被 wake，下一次 step 一开始消费 Stop 并 estop
```

- `VoiceControlHandle::submit / send` 接受 gate 构造的 `VoiceIndication`（含 query_final 的 Query）。`Stop` 永远只置原子闩锁并 wake（即使非 Stop 邮箱满也接受）；`Query（含 final marker）/ Redirect` 进一个容量 64 的 `Mutex<VecDeque>` 邮箱，满时返回 `VoiceSendError::MailboxFull`（调用线程可自行丢弃/重试），入队后 wake。只有持有 `&mut Host` 的拥有者线程才能消费邮箱、改变轮次。

### 需要宿主处理回执时

[双工示例](../kernel/examples/duplex_intent/main.rs)从另一个线程提交临时转写、定稿、迟到修订和改口。发送者用 `submit_with_ack` 区分以下结果。

| 结果 | 调用方能确认的事实 |
| --- | --- |
| `Err(VoiceSendError::MailboxFull)` | 本次未入队。普通提交和带回执的提交共享 64 个位置。 |
| `VoiceSubmission::Closed` | 急停、关闭或释放宿主后，邮箱已停止接收 Query 和 Redirect。 |
| `VoiceSubmission::Receipt(rx)` | 消息已入邮箱。宿主处理后，`rx` 最多返回一次与该调用对应的 `VoiceAck`，包括拒绝理由、排队或重定向结果。回执不含转写正文。 |
| `VoiceSubmission::StopLatched { fresh }` | Stop 已触发闩锁。只有此前没有待处理的 Stop 时 `fresh` 才为真。此结果不表示宿主已急停或设备已释放。 |

宿主线程先驱动 `step` 或 `run`，再用 `try_recv` 查结果。其他线程可以限时等待。等待超时不会撤回请求。丢弃接收端不会阻塞宿主，也不会取消已提交的工作。急停或关闭能丢弃未读消息，此时接收端只会观察到断开。没有回执时不能推断成功或直接重放。收到 `Queued` 或 `Finalized` 后仍需分别观察实际调度、轮次结束和动作回执。旧的 `submit` 和 `send` 不报告关闭或处理结果。
- `request_stop()/stop()`：设置闩锁并 wake，返回是否从 false 变为 true（幂等提示，不是“estop 已结算”确认）；`wake()` 仅唤醒宿主等待。
- 句柄是给可信本地 sidecar/embedder 的进程内 Rust API。页面的 JS、模型输出、signal 数据没有指向该句柄的调用路径；宿主也没有新增未经认证的 HTTP/回环语音端点。Phase127/131/132/133 的**显式 offline operator 模式** `hr-host voice-query`：本机操作者在 argv 中明文给出 bounded transcript，或用 `--transcript-file <path>` 从有界读取的本地明文文件输入，或用 literal `--transcript-file -` 从有界单次 stdin 输入（最多一个 stdin 源；stdin默认30000ms、可选 `--stdin-timeout-ms` 1..=600000 wall-clock读取预算，仅与 literal `-`一起合法否则usage exit2；worker内`stdin.lock().take(1,048,577)`读取经mpsc发送、调用线程`recv_timeout`；超时 typed `transcript_stdin_timeout` exit4唯一stdout error、zeroHost/zeroReq、无raw/path；helper仅在`hr-host` main返回exit4后随CLI进程退出由OS终止，不是协作取消/unlock OS read、不是daemon/嵌入清理，不覆盖config/gate/Host步骤；OS suspend/调度可延迟，不是严格实时/no-hang保证；避免 transcript 正文出现在 argv；普通文件仍是 at-rest 明文，stdin 避免 CLI 建/落盘文件但其上游 pipe producer/源文件/heredoc/父进程/OS内存/swap/日志/审计/终端日志不在CLI控制内；CLI 不做加密/匿名化/安全擦除，路径（含`-`）仍在 argv，受 OS 权限/审计/备份边界约束）；进程内真实 `VoiceGate::query`/`Host::voice_indication` 走正式 voice lane 到实际 in-process `ScriptedTransport` 并核验实际 `ModelRequest` 后才输出摘要（不是 ASR/mic/真实模型后端、不新增权利/通道/权限，详见 [VOICE-QUERY-CLI.md](VOICE-QUERY-CLI.md)）。**`hr-host` 正常常驻模式仍没有接入真实麦克风/ASR/sidecar**，没有真实后端向它投递数据；本任务不验证真实 ASR 识别质量、音频生命周期、噪声/置信度校准、网络回环认证或跨进程时延。
- 重启语义：voice 队列、去重表、known ids、闩锁/邮箱均在 Host 内存中，不写归档/配置/磁盘，也不由 HostConfig 恢复；新 Host 从空队列/空已知 id 开始。旧的宿主停止不会阻止新 Host 按配置启动。

### 核对终稿与实际轮次

### 受信程序桥接

本地 ASR 或音频滤波器若作为受信的进程内 Program 运行，可通过 `ProgramCtx::voice_indication` 把 `VoiceGate` 构造的 Query、QueryFinal、Redirect 或 Stop 交给同一个 `Host`。调用方必须持有该 Program Trigger 的 `signal` 权限，Host 仍负责 `voice.enabled`、TTL、序号、owner、准入、取消和 estop。桥接使用私有的一次性回执通道，不扩展公开的 `ProgramResponse` 枚举。取消或超时的 Program 轮次会拒绝尚未处理的桥接请求。

`ProgramCtx::stage_audio` 只接受非零且不晚于宿主时钟的 `captured_us`。Host 仅把规范 PCM16 块放进声明了完全相同 `program:<id>.<function>` 来源和 feed 的启用 Audio block，并要求接收 Trigger 对生产者拥有 Harness `read` 权限。场景代次或程序证据过期时拒绝，音频的后续时效仍由正式组装器检查。该接口是本地进程内接缝，不等于已经接入真实麦克风、ASR 后端或跨进程端点。

对同一 Host 的显式终稿，调用方可把原始 `VoiceAck` 和一次未过滤的事件快照传给 [`obs::voice::final_query_progress`](../kernel/src/obs/voice.rs)。[组合示例](../kernel/examples/composable_harness.rs)用它跟踪排队后自动启动的终稿。[双工示例](../kernel/examples/duplex_intent/main.rs)分别核对被改向的旧轮次和已提交的新轮次。

```rust,ignore
let events = host.bus().snapshot(0);
let progress = hyperreactor_kernel::obs::voice::final_query_progress(&ack, &events);
```

查询先核对 `seq`、`utterance_id` 和终稿回执种类，再按实际轮次与 Trigger 匹配提交或中止事件。未派发的终稿可能仍只看到 `Finalized`，或已被撤回、拒绝、急停。已派发时可见 `Started(round)`、`Committed(round)` 或 `Aborted(round)`。请求组装可能在 `voice.query` 记录前就中止，因此即使回执为 `Accepted` 也要核对结局。单项设备动作仍要查对应的动作回执。

仅使用同一运行实例的快照。非终稿、被拒绝的提交、丢失关键事件或序号有缺口时返回 `None`。证据不足时不能判定处理成功，也不能据此重放。该查询只读现有快照，不订阅事件，不改变轮次。

## 7. 事件与 ack 摘要（均不含 transcript 原文）

| 事件 | 何时 | data 关键字段 |
|---|---|---|
| `voice.query` | Query 获准并启动真实轮次 | status=started, seq, utterance_id, round, channel, bytes, original_bytes, truncated |
| `voice.queued` | Query 进入等待或重试时仍需等待。初次排在其他发言之后时，字节数默认沿用第 3 节的兼容规则 | seq, utterance_id, reason, queue_len, channel, bytes, original_bytes, truncated |
| `voice.query.updated` | pending **非final** partial 只替换文本（ack Updated） | seq, utterance_id, bytes, original_bytes, truncated, queue_len |
| `voice.query.finalized` | final 成功关闭 utterance：pending final revision（ack Finalized）或 new final Accepted/Queued closure | seq, utterance_id, ack_kind(finalized/accepted/queued), bytes, original_bytes, truncated, queue_len |
| `voice.query.duplicate` | 重复/迟到非final或 known 非pending 的 final 被忽略为 Duplicate（已 finalized 的 late revision 是 `voice.rejected`） | seq, utterance_id, queue_len |
| `voice.rejected` | 启用状态下 malformed/负权限/队列满/estopped/已 finalized 的 late revision（reason=utterance_finalized）/ TTL 过期 direct indication（reason=stale_event, kind=rejected）/ pending TTL 过期（reason=stale_event, kind=expired）等 | seq(若有), utterance_id(若有), reason, kind(rejected/expired) |
| `voice.redirected` | 有效 Redirect 被处理（即使全 ignored） | seq, utterance_id, superseded, ignored, cancelled_rounds, reason=voice_redirect |
| `voice.stopped` | voice 发起的第一次 Stop 已生效 | reason=voice_stop, detail(本地备注或 null) |
| `EventKind::Estop` | 同上（既有事件） | reason=voice_stop, source=voice, media_inflight |

`VoiceAck` 字段：`seq, utterance_id, kind, reason, round, queue_len, text_bytes, original_bytes, truncated, superseded, ignored`；`kind` 为 `Accepted / Queued / Updated / Finalized / Duplicate / Redirected / Stopped / AlreadyStopped / Rejected`；`Finalized` 专指 final revision 更新并关闭了已有 pending utterance（新 final 的立即获准/等待分别仍是 Accepted/Queued，closure 由 `voice.query.finalized` 事件与后续拒绝可观察）；`Rejected` 的 reason `utterance_finalized` 表示该 id 已被 final 关闭的迟到修订；`accepted()` 对非 Rejected 为 true（Duplicate/AlreadyStopped 表示幂等 no-op，阅读 ack.kind 判断实际效果）。Ack 不携带 transcript。`voice.enabled=false` 时直接返回 `Rejected("voice_disabled")`，不发任何事件、不写队列/状态。

## 8. 边界/已知限制

- **真实 ASR/麦克风、音频权限、回环/跨进程 sidecar 端点未实现、未验证**；当前是纯 Rust 本地 API 与宿主状态机测试。
- **Redirect 不自动生成后续发言**；只取消指定 pending/活跃未提交 voice 请求。
- 非final Partial 只有在 utterance 尚未准入时合并；已启动轮次的迟到非final修订是 Duplicate，不会修改已发请求。**显式 final 是可信本地语音前端/embedder 的显式 marker**（`query_final`/`is_final()`）：对 pending 修订返回 Finalized 并关闭该 id，对新建 utterance 保留 Accepted/Queued 并记录 closure，对已派发/已 Redirected/已淘汰的 id 不能回溯 finalize（Duplicate/淘汰后重新可用）；late revision 是 `Rejected("utterance_finalized")`，不修改 stored text/confidence/at_us/seq。final 不自动检测“说到一半”/句尾/自动切分，也不是 ASR、自动 Redirect 或模型层打断（本地 Stop 仍整机紧停）。
- transcript 仅作为模型输入数据；不负责检测模型层面的 prompt injection，也不会为语音内容扩权。
- 去重历史有界。Host 单独保留在途轮次及其 final 状态。即使旧记录已被淘汰，同一 id 的迟到 Query 仍返回 Duplicate，已关闭的返回 `Rejected("utterance_finalized")`。Redirect 仍能取消原轮次。在等待已发动作回执期间，重复 Redirect 会被忽略，原 id 继续保留。轮次结束且该 id 已退出历史后，id 可以重新使用。
- `max_utterance_bytes` 只界定 transcript 文本本体；JSON 封装/转义和其余模型上下文的 token 预算仍按既有模型预算/assembler 规则。只有 `max_pending` 内的 voice Query 会占用队列；事件里不会出现 transcript 原文。
- **可选 TTL 的边界**：`valid_until_us` 只是可信指示上的数据，不是权限；`None` 保留旧无 TTL 语义；`valid_until_us=0` 或小于 `now` 的 direct 输入为 `stale_event`。同 id 的 `None` 修订会按 last-revision-wins 清除已有 pending TTL（混合调用者需自行保持带 TTL 的修订；不是外部/模型可写入的路径）。deadline 仅存于内存 pending，不进入 `VoicePayload`/模型可见 JSON，不持久化（重启不恢复）。
- **跨线程 Stop 闩锁不覆盖 TTL**：`VoiceControlHandle::submit(Stop)`/`request_stop()` 直接置位 `AtomicBool` 并在宿主服务点无条件 estop；句柄无 host clock，`valid_until_us` 在此路径被忽略（安全方向是继续停机）；只有 direct `Host::voice_indication`（包括受信 `ProgramCtx::voice_indication`）和跨线程邮箱中的 Query/Redirect 受 TTL 检查。
- `Host::voice_indication(Query)` 立即尝试启动一个真实 voice 轮次（与 `Host::deliver` 的 external event 一样）；它不自己调用完整 `drive` 来泵后续设备/程序，拥有者仍需按通常方式调用 `step/run`。
- Stop 的原子闩锁是进程内协作式紧停：它不阻止可信本地代码直接调用与 voice 无关的模型 API；所有正式 `Host` 入口的长步骤检查点都由宿主状态机执行。

## 9. 测试与验收映射

`kernel/src/voice.rs` 的纯单测覆盖：gate 私有/受检构造、`query_final` 参数/校验/`is_final()`、空文本/非法置信度/序号、UTF-8 截断、有界队列、partial 单触发合并、去重/重放、清除后不复活、final 关闭/迟到 typed reject/不改 pending/随 known history 淘汰。`kernel/tests/voice_control.rs` 用正式 `HostConfig` JSON + `resolve/register` + 手工 model transport + `RecordingDevice` 覆盖：

- 默认关闭/disabled：无事件、无请求、Stop 不 estop（含跨线程句柄）；
- 普通并发槽全占时 voice 预留槽仍起真实轮次，transcript 有界数据只在该 voice 轮次请求里，普通 Trigger 不受影响；
- pending 队列有界、partial 更新只发一次、截断与 ack/事件解释、重复/过时序号、重启不恢复；
- 无 owner/错 ring/错 channel/无 inference 的负例均零请求，Stop 无模型权限仍成功；
- 跨线程 Stop 在模型等待期间唤醒 `Host::run`，清空待准入队列，零新请求/新动作，transport 被取消，唯一 `Estop{reason:voice_stop,source:voice}`，每轮一个 aborted、零 committed；重复 Stop/之后 panel/adaptor estop 只结算一次；迟到回复不复活；
- held device act 被释放/取消而不重放，设备只收到一次 voice estop；
- Redirect 只取消点名活跃 voice 轮/待准入 utterance，其他 Trigger 正常提交，未知/重复/越界 id 仅 ignored，Cancelled 后代 late result 不复活；
- 新 Host 不恢复 pending/known 状态。
- `kernel/tests/program_audio_voice.rs` 覆盖受信 Program 的音频来源/feed/ACL/时间戳门禁、正式模型音频请求、Voice Query/Stop、缺少 `signal` 的拒绝路径、帧证据过期/场景切换后对非 `Stop` 语音指示（`Query`/`QueryFinal`/`Redirect`）的 `stale_frame_evidence` 拒绝（不耗 seq、不泄原文、保留 fail-safe `Stop`），以及 `stage_audio` 对 `voice_stop` 闩锁与已停止订阅者的隔离。
- Phase142 final closure：pending final revision 返回 Finalized、只替换一次并关闭、late nonfinal/late final 均 Rejected(utterance_finalized) 不改 pending 状态、释放槽后用 final text/confidence/seq/at_us 实际请求而非迟到修订；新 final 作为 Accepted+round 或 Queued+reason 都记录 closure 且 late 拒绝；final 到达已派发/已 Redirected 的 known id 是普通 Duplicate、无 retroactive closure、之后非final仍 Duplicate；`voice.query.finalized` 事件不含 transcript；finalized 随 known 淘汰。

- 可选 `valid_until_us` TTL：direct `valid_until==now` 拒绝且不耗 seq、`valid_until-1` 只执行一次/到期重放 stale、过期 Stop/Redirect 不执行/不耗 seq；queued final 在 admission 前过期时不派发并让后续有效 pending 继续；过期槽由 direct Query 无 step 回收、恰好旧 deadline 的更新刷新后按新 deadline 过期、`next_wake_us` 精确 offer 最早 deadline 且不提前过期、换绑时过期项先记 `stale_event`/`expired` 再对其余项记 `voice_owner_changed`、无关 shared Trigger 继续工作。

这里只覆盖控制面，未验证实际麦克风和语音识别。

