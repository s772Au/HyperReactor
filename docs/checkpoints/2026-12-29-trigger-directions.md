# 2026-12-29 · 从浏览器实验走向可组合的 Trigger

> 历史注记（2027-01-02）：本文中的独立 `view` 核心工具/主动观察入口后来已被移除；观察统一由 Trigger 预输入配置（`input.blocks`、`capture.feeds`）承担。下文保留当时记录，链接的 [ACTIVE-VISION](../ACTIVE-VISION.md) 为退役存根。

[English roadmap](../../ROADMAP.md) · [设计原则](../DESIGN-COMPASS.md) · [测试入口](../TESTING.md)

**同一项任务可以换浏览器、换采样方法、换本地程序或云端模型。谁有权执行、何时必须停止、结果属于哪一轮，始终要说得清。**

早期用浏览器，便于在隔离页面上并行试验。固定八图给了请求组装一个可以复测的负载。现在要让操作者选择设备，让 Trigger 按任务调整观察方法，把适合本地完成的判断交给程序或专用模型。八图继续用于回归。它不限定每轮输入数量，也不能代表动态画面、真实模型或设备生效时延。

## 从同一个场景开始

一条观察任务持续接收变化帧。它调用本地程序，把结果作为事件交给下游。另一条任务按顺序提交动作。运行中编辑观察任务，在排队期间撤销一项授权，再用高优先级操作打断它。

协作者先复跑[并行任务用例](../../kernel/tests/change_watch.rs)，然后只替换自己负责的一段。交接时列出下一次真实请求、设备实际收到的动作、撤销和取消回执，以及另一条任务的进度。旧轮结果不能覆盖更新，重启不能重放结果不明的动作。用隔离页面或模拟设备复现，保留失败分支。缺少隔离条件时仍须拒绝不可信执行。

## 先接通三类能力

### 1. 浏览器和桌面键鼠

[宿主配置](../CONFIG.md)中可用 `device.channel` 选择已安装的浏览器通道，默认使用 Chrome。`device.viewport` 可指定宽高或 `native`，后者沿用浏览器实际缩放，需省略 `device.device_scale_factor`。当前[浏览器适配器](../../browser/adapter.mjs)使用 Playwright 和 CDP，Chrome 与 Edge 同属 Chromium。其他引擎还需各自验证。

在已安装依赖和相应浏览器的环境运行 `npm run test:ring2`。按[测试指南](../TESTING.md)切换 `HRT_TEST_CHANNEL=msedge`，用同一页面复测。先看 `BROWSER` 行的请求通道、实际产品和版本，再核对 `panel_applied_before_completion=true`。新增适配器时，按[设备协议](../ADAPTER-PROTOCOL.md)比对操作能力、坐标、导航后场景失效、元素命中与拒绝回执。

在 `device.kind` 选择 `stdio` 时，宿主可通过 `device.command` 启动受信任的设备进程。运行 `npm run test:desktop`，可在[内存窗口](../../desktop/README.md)中验证键鼠、动作拒绝和松开回执。[Windows 隐藏窗口](../../kernel/examples/desktop_window.rs)单独验证自有窗口的几何与生命周期。原生桌面输入仍需在受控窗口验证目标、焦点、多屏缩放、键盘布局和组合键。拖动时切换窗口或急停后，检查谁仍持有按键和指针，不能把后续动作交给新窗口。

### 2. 动态屏幕与视听输入

[主动观察](../ACTIVE-VISION.md)已有验证下一请求的路径。[编码器](../../kernel/src/media/encode.rs)提供 `raw`、`flow`、`rgb`、`rank`、`slit`、`boxes`、`glyph`、`trail`、`grid`。各自的输入要求见[编码说明](../ENCODINGS.md)。逐项核对采样窗口、频率、区域、图像数、字节限额、帧龄和换档后的请求。编码单测只证明相应算法行为。

[模型路由](../TRANSPORT.md)让宿主按能力选择输入。图像 API 的检查分三步。

1. 查[配置解析](../../kernel/src/host/config.rs)与[请求预设](../../kernel/src/transport/request.rs)。`deepseek-official` 预设指向 Responses 端点。[官方图像说明](https://api-docs.deepseek.com/zh-cn/guides/vision/)列出 `deepseek-flash` 的 `input_image` 用法。
2. 检查序列化后的模型名、消息角色、图片、标注和顺序。[现有 HTTP 用例](../../kernel/tests/http_image_delivery.rs)中的 `deepseek_preset_delivers_a_real_jpeg_to_the_responses_request_offline` 通过正式预设组装请求，用本地接收端检查 JPEG 与标注。还要逐个验证纯文本路由的拒绝或降级行为，以及编辑对下一请求的影响。
3. 真实账号能否接受该请求、如何计费与复用缓存，需另有授权和限额才能实测。保留各供应商的能力差异，不把一个模型的结论推广到所有端点。

音频已有[本地 WAV 到脚本模型请求](../AUDIO-FORMAL-REQUEST.md)的离线例子。先做流式 ASR 文本和视频转图，带上时间戳、来源和有效期，测试转写修订、打断、权限撤回与积压。单独核对采集、留存和外发权限。

2026-12-30 调整研究顺序，先验证文字与语音的双工决策。用[本地意图回放](../../research/duplex/intent/README.md)检查并行任务占用时的转写替换、明确改口和迟到回复。小模型只给建议。可信本地指令继续经宿主核验并返回回执。按同一批音频比较流式转写加轻量分类器与直接读取声音的模型，分别计漏停、误停、错路由、暂不判断和实际延迟。图片与视频按需加入。约 1B 到 8B 的原生视听模型保留作后续对照。

### 3. 本地程序和专用模型

[程序执行入口](../../kernel/src/host/program.rs)和[模型传输入口](../../kernel/src/transport/mod.rs)都由 Trigger 使用。优先选一个真实下游，例如本地 OCR 识别变化区域，仅将获准的结构化结果交给判断任务。验证程序慢回、代次变化、撤权、取消和云端回退。比较耗时、成功率、CPU、内存和远端 token 用量。

检测、跟踪、语音合成、外部记忆检索和围棋等专用引擎可沿用这条路径。简单程序应能直接完成操作。跨程序共享资源由内核裁决，程序内部同步由程序负责，桥接层按需接入。

## 在共同底座上组合上层模块

在仓库根目录运行 `npm run test:infra`，可以一起执行下文三个离线示例的测试与 [Trigger 集成测试](../../kernel/tests/trigger_wiring.rs)。修改宿主时先查三项行为。

| 场景 | 测试名称或筛选词 | 预期结果 |
| --- | --- | --- |
| 唯一模型槽被长流占用 | `ordered_program_receipts_progress_while_a_supervisor_holds_the_only_model_slot` | 程序仍按序推进，回执与各自票据匹配 |
| 程序切到模型 | `first_model_after_program_` | 首轮使用生效配置，后续保留历史。锚点无法解析时拒绝替换成其他前缀 |
| 在回绕周期中重启 | [`rewind_after_restart_`](../../kernel/tests/trigger_wiring/rewind.rs) | 继续原先的计数，回到正确的历史分支 |

| 方向 | 可验收的下一步 |
| --- | --- |
| SuperAgent 与实时层 | 只装长任务 Harness 时，输出期间仍能接收和处理新输入。再加 SkyDive 式 Ring1/Ring2 实时层。装载时核对重复触发、订阅、资源、授权和优先级，卸载后验证在途工作、订阅和按键归属。 |
| CachePoint 与 SICE | 用[已提交前缀](../../kernel/src/prompt.rs)试验流式增量上下文编辑。对照循环追加及压缩方案，分别查上轮历史、本轮选择后的下一请求和供应商缓存回执。固定起点、选择性替换、分支合成可按任务组合。 |
| SuperAgent Harness 并行思维（研究待办） | 借鉴 Git 的分支、提交、合并语义，将同一上下文上的不同思路作为独立的、有版本的工作尝试。探索显式工具调用、轻量意图分类器的分支建议，以及 SICE Editor 对新增或编辑内容的归类与延伸；只合并经过核验的成果，并保留来源与冲突。 |
| Harness 侧 RSI | 将 Trigger 编辑、程序版本和模型选择作为可回滚候选。固定预算并保留独立留出任务，多轮检验改进过程。一次成功或缓存命中不足以证明持续改进。 |
| 具身接口 | 从模拟传感器和执行器开始。明确时间基准、坐标系、单位、观测时效、停止方式及回执含义。分开记录命令送达、设备确认和传感器观测到的结果。 |

### Git 式并行思维：SuperAgent Harness 研究待办

这是上层 Harness 的研究方向，尚未实现，并不要求直接以 Git 作为运行时存储。借鉴 Git，而不是将模型的隐式推理或实际设备状态当作可任意合并的文件。

- **分支（Branch）**：从共同上下文的确定版本派生独立工作尝试，保留目标、父版本、状态、预算和可检查的中间成果；探索显式的并行思维工具调用。每个分支可独立完成、取消或放弃。
- **触发与归类**：借鉴现有文字与语音意图研究，用轻量模型建议何时需要开启、延伸或继续某条并行思路。SICE Editor 可把新增内容或编辑归入相关思路，供后续延伸。分类结果仅作建议，不自行扩大权限或触发未经授权的外部操作。
- **综合（Merge）**：将完成且经独立核验的成果选择性综合回父上下文；记录出处、依据、版本和取舍。若不同分支结论相冲突或父版本已变，应显式处理冲突或拒绝过期结果。合并上下文不是重放已执行的动作，也不改变授权与取消契约。
- **首轮验收**：在受控、无外部副作用的任务中，比较同等预算下串行与并行尝试的结果正确性、时延、成本及重复工作量；检查并发分支独立完成、取消、父上下文编辑后过期结果拒绝、冲突保留与出处可追溯。先验证可用性，再决定是否扩展触发模型或底层接口。

### 对比持续追加、整段摘要和局部编辑

在仓库根目录运行[离线对照](../../kernel/examples/compare_context_policies.rs)。它使用同一组脚本、宿主时钟和临时 SQLite 归档。每种策略独立运行四轮，不需要模型账号或浏览器。

```sh
cargo run --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --features sqlite --example compare_context_policies
cargo test --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --features sqlite --example compare_context_policies
```

前两轮记录订单的长期搬运要求和临时提货计划。第三轮流式输出更正，三组在更正前收到相同的输入。第一组只追加。第二组通过 `edit` 将四条历史换成一条手写摘要。第三组保留前两条，只替换临时计划。宿主提交后，示例重读第二轮原节点，核对第四轮实际请求和工具回执。

| 输出 | 读法 |
| --- | --- |
| `notes` | 临时计划额外包含的扫描记录数，分别取 0 和 32 |
| `input_json_bytes` | 第四次请求的 `ModelRequest.input` 序列化字节数，包含实际传入的编辑调用和回执，未计入工具定义、外层请求或网络开销 |
| `unchanged_history_items` | 从头逐项比较，第三轮原有四条历史中连续相同的条数 |
| `detail`、`obsolete` | 用户或助手正文是否还带有搬运要求和已过期的计划。三组正文都必须带有订单号和新计划，工具参数或回执中出现相同文字不计入 |
| `cached_tokens` | 脚本没有供应商用量回执，显示 `unknown`。单凭前缀相同无法确定缓存命中量 |

短历史下，调用和回执会使局部编辑比追加多用字节。加长过期段后，局部编辑保留原搬运要求，输入不再随这段内容增长。本例的整段摘要刻意省去搬运细节，换摘要就应重新核对信息保留情况。这些结果只适用于该样本和序列化口径。

### 试用一个程序候选，核对采纳与回滚

从仓库根目录运行[程序选择示例](../../kernel/examples/evaluate_program_routes.rs)。

```sh
cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example evaluate_program_routes
```

示例在临时 Host 内让 Ring1 程序逐条调用同一个 Ring2 Trigger。候选程序只收到合成的前景变化量与背景噪声，评分器保留标签。每次试用有 4 条校准样本和 4 条留出样本。每条样本分别调用当前程序和候选程序各一次，共计分 16 次。两次试用复用校准集，留出集互不重叠。示例按轮检查两端实际启动和完成的程序，未比较耗时或算力成本。

输出两行 JSON。只有校准正确数提高、留出正确数不降且留出误报不增加，才保留候选。第一行的灵敏阈值把校准正确数从 3 提到 4，却在留出集多报两次。评分器恢复原程序及其版本，Trigger 的配置版本前进到 3。第二行的去噪规则通过比较，配置版本前进到 4。两次决定后均另发一次不计分的调用确认当前路由。测试还覆盖错误程序版本和过期回滚请求。

两个候选与数据均预先固定。这个例子验证 Harness 的评估和撤回流程，持续改进仍需独立任务、候选生成与多轮复验。

运行 `cargo test --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example evaluate_program_routes` 复验失败路径。候选在评分或确认时失败，评分器会在调用结算后按试用版本撤销候选，并在额度允许时另发一次调用核对原程序。失败的试用不出分。若原程序的确认也失败，示例报告恢复未确认。超时或程序线程尚未退出时，示例结束这次试用，不继续切换路由。

可在上面的 `cargo run` 命令末尾追加 `-- --max-calls 33`。两轮共享额度，Ring1 的一次测量请求获准后计一次，包含确认和下游失败。一次成功测量会启动 Ring1 和 Ring2 各一次。此额度只约束本例的测量次数，不估算模型费用、算力或执行时间。每轮至少需要 10 次余额才能开始，覆盖 8 次基线、至少 1 次候选和 1 次确认。评分开始前还会核对当前程序和配置版本，并为回滚预留版本号。

额度为 33 时，第一轮用去 17 次，第二轮评分中断，最后一次测量确认已恢复原程序。预期只输出第一轮评分，标准错误显示 `measurements=33 limit=33` 和 `BudgetRestored { revision: 5 }`，进程以非零状态结束。改为 34 可完成两轮。若候选确认失败且用完最后一次额度，评分器恢复配置并报告 `RestoreUnconfirmed`，不会超额调用。

若应用为任一 Trigger 设置了 `limits.max_fires`，试用前会分别核对两端剩余次数。完整一轮最多计分 16 次再确认 1 次，双方各需至少剩 18 次，给下一个调用者留 1 次。测量余额只有 10 次时，双方各需剩 11 次。次数不足时报 `FireLimitBeforeTrial`。若候选确认失败，评分器先恢复配置，再检查额外确认是否会耗尽任一端，无法保留下一次调用时报告 `RestoreUnconfirmed`。

### 离线复验长任务与可选实时层

在仓库根目录运行 `cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example composable_harness`。[示例](../../kernel/examples/composable_harness.rs)让 Ring0 的脚本模型保持输出流打开。独立的低权限入口通过 `VoiceGate` 接收两条合成文本，核对重复输入、回复提交和第二轮读到的第一轮回复。基础和叠加模式的并发上限分别是 2 和 3，都为语音保留 1 个名额。

```text
layered=false replies=2 deliveries=[] draft=committed
layered=true replies=2 deliveries=[1, 0] draft=committed
```

`Host::register` 每次注册一个 Trigger。叠加模式先让独立任务占用槽位 3。应用装好 Ring1 转发器后，Ring2 监听器注册返回 `Occupied`，应用只撤回本次取得的转发器句柄。此时发送 `reply-ready` 应启动 0 轮，原占槽任务仍能提交。释放槽位后重试成功。示例还核对越级授权和重复装载均被拒绝。

每次回复提交后，应用发送无载荷的 `reply-ready`，Ring1 程序据此发出 `highlight`。第一次信号启动 Ring2 监听器按住模拟 Shift。定向卸载监听器后，示例按原轮次核对 `input.released` 回执。第二次转发仍完成，启动的监听轮数为 0。这里验证同一宿主内的独立任务，未向已打开的模型请求追加用户消息，也未接入麦克风或实际键鼠。

运行 `cargo test --offline --locked --all-features --manifest-path kernel/Cargo.toml --example composable_harness edit_inbox_history_while_drafting`，核对长流期间第二次插话的请求保留可复用的固定输入首项、将首轮答复替换为摘要并附上本轮问题，原归档仍保留首轮答复（仅对照本地前缀，未测云端缓存命中率）。

默认演示只撤销监听器。运行整层卸载测试，在转发器仍运行时撤销 Ring2 监听器和 Ring1 转发器。

```sh
cargo test --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example composable_harness unload_both_reactions_while_drafting
```

整层卸载后，第二次插话仍能提交，通知不再启动转发轮。程序本体保留。示例在原槽位重装两个 Trigger，旧流的迟到完成事件被拒绝，停用期间的通知也不会补发。第三次插话提交后，新转发器和监听器各启动一次。测试分别核对两代运行中的重复装载被拒、转发器取消确认、迟到信号被拒和模拟 Shift 的按轮释放回执，最后确认草稿提交。加上 `-- --nocapture` 可看到 `replies=3 deliveries=[1, 1] draft=committed`。

示例的 `mount_unique` 在装载前检查当时的有效订阅，包括暂停的订阅。后续编辑或新装载仍可改变订阅关系。需要多播的应用可直接调用 `mount_reaction`。

## 平台与性能

Windows、Linux、x86、Arm 分开记录操作系统、目标架构、工具链和启用的特性。同一合成用例交叉复测，共享失败样本的最小描述。RISC-V 和更多系统按可用环境增加验证。先在用户态定位热点，再决定是否需要操作系统层支持，同时比较权限、故障隔离、恢复和维护成本。

测量冷启动、动态画面、未命中、轻重混跑、慢采集和过载。分段记录触发、组装、首 token、首个可执行动作、派发、确认和整轮清理。看各类任务的完成量、最长等待、撤销、尾延迟、失败和归档成本。固定八图的受控 P99 低于 1 ms 仍是研究目标，计入序列化和完成成本。采样要求见[路线图](../../ROADMAP.md#portability-and-performance)。

### 离线测量程序动作和清理

从仓库根目录运行[程序输入示例](../../kernel/examples/bench_program_input.rs)。末尾数字是每组的采样次数。三组分别模拟正常执行、设备拒绝和动作在途时撤销。每次采样使用新宿主、合成场景和记录设备。

```sh
cargo run --offline --locked --release --all-features --manifest-path kernel/Cargo.toml --example bench_program_input -- 20
```

输出为 JSONL。先检查每组 `summary.unmatched` 为零，再按 `arm` 分组查看样本。预期的拒绝和撤销也要核对终态。计时从投递前开始，单位为微秒。比较 `us.send`、`us.receipt` 和 `us.drained` 可以区分设备派发、动作结算和清理。若 `release_pending_at_idle` 为真，首次空闲时仍未收到释放回执。清理计时包含必要的释放确认，归档写入可能仍在进行。跨平台复测时保留首行的构建与轮询参数。

## 离线复核

在仓库根目录运行，首次需备好 Rust 依赖。各组分别验证并行安全、上下文编辑、程序执行、图像和音频边界。使用本地合成输入，无需真实账号或桌面输入。

```sh
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test change_watch priority_management_edits_and_interrupts_a_watcher_while_an_ordered_peer_commits
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test trigger_wiring context_edit_applies_to_the_next_request_and_leaves_the_committed_branch_unchanged
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test actions_extended --test ring_autonomy --test w7_program_frames
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test active_vision --test media_encode --test http_image_delivery --test docs_model_routes
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test audio_formal_request_cli
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test voice_control -- queued_recipient_change_
```

最后一组使用脚本提供的转写文本，核对接收者变化后旧文本不会转交给新任务。语音识别质量和在线模型接收情况需要单独测量。

提交前核对当前主线、在途分支和 PR。写明受益者、已验证的调用路径、受影响的并行任务、反例和回退条件。只共享必要的合成复现材料。
