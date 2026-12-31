# 请求组装缓存与公平性（T-ASSEMBLY / P1-G）

本文说明 `kernel/src/request_cache.rs`：按版本共享不可变片段、增量维护上下文预算、只处理后缀差量的请求组装缓存，以及一个带背压的组装队列。本模块是独立模块，**默认不参与出站请求**；`kernel/src/host/assembly.rs` 已有一个默认关闭的 opt-in 影子校验接线（`Host::enable_request_cache_shadow`，见第 10 节），尚未切快路径、不声称性能收益；完整接入指南见第 6 节。

代码位置：

| 文件 | 内容 |
|---|---|
| `kernel/src/request_cache.rs` | 片段、缓存、增量预算、组装、朴素对照、队列 |
| `kernel/tests/request_cache.rs` | 解析期望测试：共享、版本、预算、协议等价、授权、降级、队列 |
| `kernel/examples/bench_assembly.rs` | 100K Token 前缀 + 8 图的组装耗时分布，缓存 vs 朴素 |

## 1. 背景

宿主每轮组装请求时会把图片 URL 字符串、工具定义数组、输入数组各自 clone 一遍，再构造历史上下文并做预算估算（`host/assembly.rs:457,489–516,557–559`）。审计里 8 图 1,166,312 字节的输入，组装 P50 3084.3 µs、序列化 P50 1821.4 µs，合计 P50 4975.3 µs。短文本下成本很小，上下文到几十万 Token、附带大量预卷图片时成为热路径负担。

本模块把不可变内容移出每轮路径：片段按版本序列化一次并共享，预算按片段缓存后相加，组装时只把片段拷进一个连续缓冲并序列化后缀。

## 2. 片段与版本

### 2.1 片段

`Segment` 是一个不可变片段：预先序列化成 `Arc<str>`，并记录字节数与 token 估算。

| 种类（`SegmentKind`） | 内容 | 落到请求体的位置 |
|---|---|---|
| `System` | 系统前缀（指令） | `input` 数组里的条目 |
| `History` | 一个检查点增量（或整段前缀） | `input` 数组里的条目 |
| `Tools` | 工具定义目录 | 顶层 `tools` 数组 |

片段的序列化形式是**逗号连接的紧凑 JSON、不带外层方括号**，因此多个片段可以直接拼成一个数组。`Segment` 从不原地修改：内容变了就是新版本、新片段；克隆 `Arc` 只增加引用计数，不复制内容。

**空片段**（一个值都没有的片段，例如新实例根前缀 `CachePoint::committed(Vec::new(), …)` 的 delta）不写任何字节、也不写分隔符，因此不会留下多余逗号。结果里 `item_segments` 是真正写进请求体的片段数，`empty_segments` 是被跳过的空片段数。

### 2.2 版本与缓存键

`AssemblyCache` 按 `SegmentKey { kind, version, readers }` 缓存片段：

- **同键、同模型限制** → 返回同一个 `Arc`，不重新序列化、不复制内容（`stats.hits`）。
- **同键、模型限制变了** → 字节共享（`Segment::shares_fragment`），只从字节重新推导估算（`stats.reestimates`）。
- **新键** → 序列化一次（`stats.builds`）。

版本由调用方分配：同一个 `(kind, version, readers)` 必须始终对应同一份内容，缓存**不校验版本背后的内容**。版本变化只影响它自己的条目：工具目录换版本不会动系统前缀与历史片段（测试 `a_new_version_invalidates_only_its_own_segment`）。

版本用错（同一版本号配了另一份内容）时，`segment()` 会照常返回旧字节并计入 `hits`，没有任何信号。为此提供 `segment_verified()`：它把传入的值序列化后与缓存片段逐字节比较，不一致就记一次 `stats.collisions` 并替换条目。它每次多一次序列化，宿主只在调试构建、审计模式或抽样轮次里调用，不在每轮调用。

缓存有默认的条目数和序列化字节上限，并按最近使用顺序淘汰。它仍然支持显式生命周期管理：

- `invalidate(kind)` 丢掉某一类的全部条目；
- `prune_to(kind, &[versions])` 只保留列出的版本——宿主持有检查点链时用它把缓存收到活链上；
- `clear()` 全清。
- `AssemblyCache::with_limits(CacheLimits { max_entries, max_bytes })` 可为受控环境设置更小的上限；淘汰次数计入 `CacheStats::evictions`。

`AssemblyCache::resident_bytes()` 返回当前序列化片段的驻留字节数，供宿主
资源监控和回归测试使用。缓存是优化层，调用方若需要某个片段跨淘汰继续存在，
应保留 `Arc<Segment>`。宿主仍应在每轮按活链调用 `prune_to`，在关闭、失配或
重建时调用 `clear`，并把驻留字节与自动淘汰计入内存预算或诊断输出。

### 2.3 授权范围

每个片段带一个可读者范围 `Readable`：reader id `0..64` 上的位掩码（`MAX_READERS = 64`）。宿主把自己的主体（实例句柄、Ring、来源）映射到这些 id。

- 不在范围内的片段**不进入请求体**，并在结果的 `excluded` 里带原因（`NotReadable { reader }`）。
- **范围是缓存键的一部分**：同一份内容、不同范围是两个条目，不跨权限复用视图。审计报告明确要求不要为加速跨权限复用视图，这里用键保证。
- 越界 reader（≥ 64）落到空范围，即拒绝。

## 3. 预算增量维护

每个片段缓存一份 `Estimate { text_tokens, image_tokens, envelope_tokens, tokens, units, bytes }`，口径与 `budget::estimate` 完全一致（`host/assembly.rs::item_of` 的映射：内容块或整项字符串 `content`、`arguments`、`output`；历史里的图片按 `u32::MAX × u32::MAX, Detail::High` 计）。

组装时**不遍历历史**，只做加法：

```
overhead = per_request + Σ 片段 envelope + 后缀 envelope
text     = Σ 片段 text     + 后缀 text
image    = Σ 片段 image    + 后缀 image
input    = overhead + text + image + tool_tokens
total    = input + reserved_output
```

`BudgetSummary` 是增量结果；`recompute_full()` 是对照：它从片段字节重建 `RequestShape` 并调用 `budget::estimate`。两者逐字段一致由 `BudgetSummary::differences()` 判定，测试用 300 组随机序列（片段数、条目大小、工具数、后缀块、固定标记、降级规则、锚点、输出上限、模型窗口）验证，并覆盖"超预算被拒"与"降级"两条路径。

片段的估算是在**某组模型限制下**算出来的。组装时若发现片段的估算属于另一组限制，直接以 `AssemblyError::StaleEstimate` 拒绝，绝不把旧估算混进新请求；宿主用当前限制重新 `segment()` 即可（字节仍共享）。

**多模型宿主按模型各持一份缓存**：限制一变，缓存里每个片段的估算都要重新推导（`stats.reestimates`），两个模型交替使用同一份缓存会把这段成本付在每一轮上。

锚点（`Parts::anchor`）指向"与兄弟轮次共享的最后一个片段"，其后的片段算本分支自己的增量。锚点按下标映射到**被包含**的片段上：越过末尾即最后一个被包含的片段；只命中被排除片段即视为无共享前缀。

## 4. 组装

`assemble(parts, suffix) -> Result<AssembledRequest, AssemblyError>`：

1. 授权筛选（片段范围、种类与槽位是否匹配）。
2. 增量预算；按调用方给的 `DegradeRules` 降级后缀。
3. 把片段按顺序 `extend_from_slice` 写进一个连续缓冲（`Vec::with_capacity` 一次分配），**只序列化后缀**。
4. 返回字节数、预算报告、是否降级与降级原因。

返回体 `AssembledRequest` 里 `copied_bytes` 是写进缓冲的全部字节，`suffix_bytes` 是其中来自序列化后缀的部分——测试据此断言"每轮只处理差量"。

### 4.1 请求体布局

对象键一律按字典序写出（`serde_json` 对 `Value` 的写出顺序），因此**与用 `json!` 构造再序列化的请求体逐字节相同**：

```text
{"input":[片段条目…[,后缀条目]][,"max_output_tokens":N],"model":M,
 ["reasoning":{"effort":E}],"stream":true[,"tool_choice":C][,"tools":[工具定义…]]}
```

测试对 6 种输入（无图 / 1 / 4 / 8 图、32 / 256 KiB 历史、100K Token 前缀）断言两件事：

- 缓存组装结果与朴素实现（逐段序列化再拼接）**逐字节相同**；
- 与 `transport::build_body` 为等价 `ModelRequest` 生成的请求体**逐字节相同**。

另外两组测试覆盖边界：空片段（空增量夹在非空增量之间、只有空片段 + 后缀、只有空片段无后缀、空工具目录）与含 Unicode、转义、控制字符和 `function_call` / `function_call_output` / `tool_search_output` 形状的输入，输出都必须是合法 JSON 且与 `transport::build_body` 逐字节相同。

### 4.2 provider 的工具策略

`Parts::send_tools`（默认真）决定请求体带不带 `tools` 与 `tool_choice`。`send_tools: false` 的 provider（如 `transport::ProviderConfig::opendesign_amr`）两者都不发，此时工具目录既不进请求体也不计入预算（测试 `a_provider_that_does_not_send_tools_gets_no_tools` 对两种 provider 都断言逐字节相同）。

**本模块不校验 provider 的模型白名单、effort 白名单与输出上限**：`transport::build_body` 会拒绝未知模型、不在白名单的 effort 与超限的 `max_output_tokens`，而本模块直接写出请求体。接入时宿主必须自己按 provider 策略校验这三项，再把字节交给传输层。

### 4.3 降级

规则由调用方给（`DegradeRules`），与宿主口径一致，顺序固定：

1. **采集预算**：图像张数、URL 字节、视觉 token 三项依次裁剪，丢最旧且未固定的图像；全部固定时报告"预算无法满足"，一张不丢。
2. **上下文窗口**：`truncate_suffix` 为真时，先丢最旧未固定图像，再丢最旧未固定块；`keep_last_block` 为真时最后一块保留。
3. 仍放不下 → `AssemblyError::OverBudget { over_by, fixed_tokens, reason }`，**绝不静默截断**。

本模块**不做历史压缩**：那需要本路径不具备的授权，由宿主规划并报告（`CompactionDeferred`）。

## 5. 队列与背压

`AssemblyQueue` 让大输入不在宿主线程上同步组装。

```rust
let queue = AssemblyQueue::new(QueueConfig::default(), |job: Box<dyn FnOnce() + Send + 'static>| {
    std::thread::spawn(job);          // 调用方提供的执行器
});
let ticket = queue.submit(AssemblyJob::new(bytes, move || assemble(&parts, &blocks)))?;
// 宿主线程之后只做这件事：
if let Some(result) = ticket.try_take() { /* 交给传输层 */ }
```

- **有界的在途字节数**：`max_inflight_bytes`；每个被准入的任务按 `bytes` 计费，直到结果被取走、票据被丢弃或取消。
- **大输入异步**：`bytes > small_bytes` 的任务一律交给调用方提供的执行器（`AssemblyExecutor`），提交立即返回。
- **满时显式拒绝**，不排队等待：`TooLarge`（单任务超过本 lane 全部额度）、`BytesExhausted`（在途字节不足）、`LaneBusy`（本 lane 任务数已满）。

**计费什么时候结束**：结果被取走、票据被丢弃或取消，以及任务本身没跑成——执行器把任务丢了、或者工作闭包 panic——这三种情况都归还字节。panic 与被丢弃的任务不会让票据永远 pending：任务会以 `AssemblyError::WorkerFailed { reason }` 报告，票据照常 ready。实现上任务由一个带 `Drop` 的守卫包着，任务状态在最后一个引用消失时归还仍被计费的字节。

**计费数字由调用方给**：`AssemblyJob::bytes` 队列不校验。`Parts::estimated_bytes()` 是**估算**（片段与分隔符精确，假设后缀文本、URL、模型名不需要转义）；`Parts::max_bytes()` 是**严格上界**（每个待序列化字节最多膨胀成 6 字节）。要硬上界就用 `max_bytes()`，代价是内容里全是引号或控制字符时最多按 6 倍计费。

### 5.1 公平策略

两条 lane，按任务字节数划分：

| lane | 条件 | 额度 | 执行 |
|---|---|---|---|
| 小 | `bytes ≤ small_bytes` | `max_inflight_bytes`（含保留） | `inline_small` 为真时在提交线程上就地组装 |
| 大 | `bytes > small_bytes` | `max_inflight_bytes − reserved_small_bytes` | 一律交给执行器 |

**大请求永远不能占用为小请求保留的字节**（`reserved_small_bytes`），并且同时在途的大任务数不超过 `max_large_inflight`（默认 1）。因此：

- 小请求不会**被拒绝**在大请求后面——大 lane 忙时它照样被准入；
- 第二个大请求被显式拒绝，而不是排在前一个大请求后面（它可能要几毫秒）；
- 没有任何任务会"静默等待"。

**"小请求不被饿死"的成立条件**：

- `inline_small: true`（默认）——小请求在提交线程上就地组装，大请求还在跑它就完成了。公平性测试覆盖的是这一种。
- `inline_small: false`——小请求也走执行器，它被准入但要等执行器有空闲 worker 才完成；**单 worker 被大请求占住时它会等**（测试 `with_the_executor_alone_a_small_job_waits_for_a_free_worker` 把这个行为固定下来）。宿主关掉 `inline_small` 又要这个保证，必须给执行器至少两个 worker。

默认配置：`max_inflight_bytes` 8 MiB、`reserved_small_bytes` 1 MiB、`small_bytes` 64 KiB、`max_large_inflight` 1、`max_small_inflight` 64、`inline_small` true。

### 5.2 宿主线程只做什么

1. `submit`（准入是加锁记账，微秒级）；
2. 之后的 step 里 `try_take`（不阻塞）；
3. 被拒绝时按原因决策（重试、降级、或以原因失败本轮）。

宿主线程**不**组装大输入、**不**阻塞等待（`Ticket::wait_ready` 只给测试和非宿主线程用）。

## 6. 接入指南（`host/assembly.rs` 怎么改）

现状（每轮）：`responses_request` 克隆全部历史与工具 → `body["tools"].as_array().cloned()` → `body["input"].take().as_array().cloned()` → `suffix_parts()` 再克隆 URL 与文本 → `estimate()` 再克隆全部文本构造 `RequestShape` → `ModelRequest { input: body["input"].as_array().cloned(), .. }` 又克隆一次。

接入后的形状：

1. **队列放在哪**：宿主进程级，`Host` 的一个字段（与 `llm_rounds`、`prepared` 并列），整个进程一份；执行器用宿主已有的常驻 worker（P1-E）或 `std::thread::spawn`。**不要每轮新建队列**。
2. **缓存放在哪**：同样进程级，`Arc<Mutex<AssemblyCache>>`；worker 线程组装时也要读它。**发往多个模型的宿主按模型各持一份**（限制一变，缓存里每个片段都要重新推导估算）。
3. **版本从哪来**（宿主负责，缓存不校验内容——这是硬性责任，漏一条就会静默发出旧内容）：
   - 系统前缀：绑定前缀时的单调版本号，`retarget_prompt` 换前缀即递增；
   - 工具定义：目录版本必须覆盖**所有**会改变目录的因素：`recipe.core_tools`、`recipe.advanced_tg`、`recipe.search_enabled`、**`recipe.point.core`（前缀自带的目录本身）**，以及 **`turn.executor_only()`**——它为真时 `responses_request` 把整个目录换成单个 `run` 工具，枚举来自 `recipe.routes`。漏掉 `executor_only` / `routes` 就会静默发出另一套工具集；
   - 历史前缀：每个检查点一个版本，**不能用链上下标**：`CachePoint` 没有 id，`retarget_prompt` 换前缀时链上下标不变而内容变了。宿主必须给"内容变了"发新版本（例如 `Arc<CachePoint>` 的指针身份加一个代次计数器，或对 delta 做内容哈希），并用 `prune_to(SegmentKind::History, &活链版本)` 收缓存；
   - 自检：调试构建、审计模式或抽样轮次里用 `cache.segment_verified(...)` 代替 `segment(...)`，版本用错会记进 `stats.collisions` 并替换条目。
4. **reader 映射**：把 `turn.source()` 映射到 `0..64` 的稠密 id；片段范围由宿主决定（系统前缀与工具目录可对所有 reader 开放，历史片段按 ACL 给范围）。**不要为了命中放宽范围**。
5. **`assemble()` 改成**：
   - 取片段（`cache.segment(kind, version, readers, values, &limits)`），构造 `Parts`（model / effort / max_output / tool_choice / send_tools / limits / reader / rules）；`send_tools` 按 provider 的 `send_tools` 设；
   - 后缀用 `SuffixBlock` **直接借用** `PreparedImage.url` 与已生成文本，不再 clone；
   - 字节用 `parts.estimated_bytes(&suffix)`（估算）或 `parts.max_bytes(&suffix)`（严格上界）；`> small_bytes` 走 `queue.submit(...)`，否则就地 `assemble`；
   - 结果 `AssembledRequest.bytes` 已是完整请求体（与 `transport::build_body` 逐字节相同），直接交给传输层写；**但 provider 的模型白名单、effort 白名单与输出上限仍要宿主自己校验**（见 4.2）；`budget` 填 `round.assembled`；`degradations` 映射到宿主 `Degradation`（宿主 `ImageBudget` 多一个 `feed` 字段，接入时补上）；`excluded` 与 `empty_segments` 记事件。
6. **仍由宿主做的**：compaction 规划与 `CompactionDeferred`、缺帧降级（`degraded_request`）与 `frame.missing`、模型参数解析、撤权与停止优先级。

`DegradeRules` 与宿主现有口径一一对应：`max_images` / `max_image_bytes` / `max_image_tokens` 取 `config.capture.budget.*` 与 `HostConfig.budget` 的最小值；`truncate_suffix`、`keep_last_block` 对应 `degrade_suffix` 的行为。

## 7. 实测对照

`cargo run --offline --release --all-features --example bench_assembly`（400 样本 / 行，40 次预热，最近秩分位数）：

机器：ARMv8 (64-bit) Family 8 Model 1 Revision 201, Qualcomm Technologies Inc；12 逻辑处理器；aarch64-windows。

输入：100 条 3500 ASCII 字节的历史条目分 4 个增量（100,721 token，365,473 字节）+ 33 条工具定义；后缀 8 张约 140,000 字节的 data URL + 1 个每轮变化的文本块。请求体 1,486,122 字节，其中后缀序列化 1,120,582 字节。两条路径的请求体逐字节相同。

| 场景 | 样本 | P50 µs | P95 µs | P99 µs | 最大 µs | 分配次数 | 分配字节 | 复制字节 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| cached（缓存组装） | 400 | 658.8 | 799.1 | 1039.8 | 1257.4 | 10.0 | 1,486,877 | 1,486,124 |
| naive（每轮 clone 全部片段） | 400 | 2145.4 | 2708.2 | 3194.4 | 3775.5 | 3543.0 | 4,944,305 | 1,486,124 |
| control（仅全量重算预算） | 400 | 1278.7 | 1891.0 | 2407.7 | 3423.1 | 3159.0 | 2,573,429 | 0 |

上表是独立复核者复现的那一次（缓存相对朴素 P50 3.26×、P95 3.39×、P99 3.07×）。**绝对耗时与尾部比值随机器负载波动**：实现者首次运行是 3.27× / 3.89× / 3.83×（cached 531.1 / 749.3 / 1141.5 µs），在同机有其它任务压着时的一次运行掉到 2.77× / 1.34× / 1.18×。**不随负载变化的是结构性数字**：请求体字节、三行的分配次数（10 / 3543 / 3159）与分配字节（1,486,877 / 4,944,305 / 2,573,429）在所有运行里完全一致。引用时以量级与结构性数字为准。

两点读法：

- **朴素行是保守基线**：它只做"克隆 + 序列化 + 一次全量估算"，而宿主今天还会多次克隆输入数组、并在每丢一个块后重新估算。审计里同规模输入的宿主实测合计 P50 为 4975.3 µs，高于本表的 1736.7 µs。
- **control 行说明增量预算的价值**：只算预算（不产生请求体）就要 1278.7 µs，比缓存组装整轮（658.8 µs）还慢；增量预算把这一段从每轮路径上拿掉了。

缓存行剩下的时间主要花在后缀上：1.12 MB 的图片 URL 每轮仍要序列化（占请求体 75%）。这部分属于"差量"，按简报不在本模块的预序列化范围内，见第 8 节。

## 8. 已知问题与没做的项

- **尚未切请求快路径**：`host/assembly.rs` 目前只有默认关闭的 opt-in 影子校验（第 10 节）；出站仍走原组装路径，第 6 节是后续接入指南。
- **后缀里的图片 URL 每轮仍要序列化**。P1-F 交付"已序列化图块"后，应当让后缀块直接携带预序列化片段（与 `Segment` 同思路），本模块尚未提供该变体；届时缓存行的 P50 还会明显下降。
- **版本由调用方保证**：同一键对应同一内容，`segment()` 不校验，版本用错会得到旧内容而不是报错；`segment_verified()` 能查出来，但它每次多一次序列化。
- **不做 provider 校验**：模型白名单、effort 白名单、输出上限仍由宿主或传输层负责（见 4.2）。
- **授权范围只有 64 个 reader id**；更多主体需要宿主自己分批或改用别的映射。
- **在途字节是调用方给的数字**，队列不校验实际大小：`estimated_bytes()` 是估算，`max_bytes()` 才是严格上界。
- **关掉 `inline_small` 后公平性退化为"被准入"**：小请求完成与否取决于执行器有没有空闲 worker（见 5.1）。
- 朴素实现（`request_cache::naive`）标了 `#[doc(hidden)]`，随库编译但不在公开文档里，只供测试与基准对照，宿主不应使用。

## 9. M3 组装拷贝收敛（task-151，perf-media-9d）

本节是 `host/assembly.rs` + `host/llm.rs` 的直接优化，不是把 request_cache 接入生产，也没有跨轮/跨授权缓存。
- `PreparedInputs` 内部用 `Arc<PreparedBlock>` 保存不可变准备快照，`RoundInputs` 只按原 precedence/generation 借用；一轮可 O(1) 捕获快照，准备 store 之后替换/清空不会改变已经捕获的那轮。
- 最终后缀仍由 `SuffixPart` 生成；普通轮不再在 assembly 立即深拷整个带 data URL 的 `Value` 给 `commit_suffix`。`CommitSuffix` 只保存小文本/注解、以及图片在读入时对应的不可变 prepared block Arc+index；`llm::commit` 在真正提交历史时 `take` 并 `materialize` 出一个独立 owned `Value`（URL string 在此时才 `clone`）。outgoing `ModelRequest.input`、history/CachePoint delta、prepared store 仍互不 alias 可变数据，提交后内容与原先完全一致。ephemeral view 的提交后缀仍排除 view 图片并保留短 omission note；易失 clock/Grace notice 仍不进两者。
- resolve 克隆到 prompt 的图片 URL 由分配指针登记 origin（只是本轮自己刚移动的 String allocation 身份，不读内容启发式），`suffix_parts` 优先用该 origin 取 prepared 元数据，避免对每张几百 KB 的 data URL 做全串比较；未登记/空 URL 仍回退原来的 nth-occurrence URL 相等规则，重复 URL 各用自己的注解。
- 权限/omission/预算/degradations/tool33/CachePoint包含/内容与测试均未改；当时没有新增长命缓存、token、失效面。仅解决“每轮额外深拷贝和全串比较”；hard P99<1ms 仍未达（见 PERF M3 9D 与证据 REPORT）。
- **Phase12 后续（local candidate）：** 为进一步去掉重复 identical 轮里 `materialize` 的约312µs/4.8MB URL复制，`CachePoint.delta` 内部改为不可变 `Arc<Value>`，并增加每 Host 最多2项的 `CommitSuffixCache`：只对 prepared images+小文本的 commit suffix，且仍存活的同一 `PreparedBlock`/detail/note/text（Weak身份验证）命中时复用既有 owned `Value` 的 Arc；首次及不同/audio/literal suffix仍全新materialize。缓存只读共享，不新增可变别名；wire/持久化JSON、读回、rewind/compaction/edit/ephemeral view语义不变。仍是本地实验候选、非最终性能认证。


## 10. 宿主影子接线（opt-in 正确性阶段）

`kernel/src/host/assembly_cache.rs` 在 `host/assembly.rs` 的最终 `parts` 处（volatile `Notice` 已剔除、尚未 `suffix_item`）接入 `AssemblyCache`，由 `Host::enable_request_cache_shadow(true)` 显式开启，**默认关闭**；`Host::request_cache_shadow_stats()` 返回 `RequestCacheShadowStats`。候选请求与权威 `ModelRequest` 逐字节对照（`transport::build_body` 的序列化），并与 `BudgetSummary::from_report(host.estimate(...))` 的全部字段对照（段号除外，按每段 items/tokens 对照）。**只有通过 `check_dispatch` 的轮次才进入比较并计 `eligible`**；字节和预算全等计 `matches`；字节或预算不一致计 `mismatches`、记录首个差异并清空影子缓存；候选 `assemble` 拒错或期望 wire 构造失败计 `errors` 并同样清缓存（装配错误发生在 eligible 之前，比较错误发生在 eligible 之内）。`ineligible` 是未进入候选构造的轮次。候选**永不发送**：返回 transport 的仍是原有 `ModelRequest`/`DispatchRequest`（含 shared-image slots 与 `host::llm` 之后追加的 clock/Grace notice）。本阶段只验证正确性，不改变热路径，没有性能数字；关闭时最终轮只多一次原子开关读取，开启时仅影子状态有额外分配，`enable_request_cache_shadow(false)` 释放全部影子缓存/witness/计数器。

键与版本（宿主负责，缓存不校验内容）：

- **历史**：每个活链 `CachePoint` 的 `Arc` 身份（`Weak` 验证 + 单调版本号）；新检查点→新版本，未变的祖先复用；每轮 `prune_to(History, 仍有存活 CachePoint 的版本)`（保留兄弟 Trigger/reader 仍存活的检查点，不按单条链裁剪）。`retarget_prompt`/重建换 `Arc` 即新版本，不以链上下标当版本。空 delta 是空片段，不写字节。**provider 副本规范化**：缓存取的是 `CachePoint.delta` 的克隆，克隆上逐项执行与 `Profile::request_with_renewal` 相同的 `strip_host_only_image_fields`（移除历史 `input_image` 的 host-only `pinned`）；存储的 `CachePoint` 不被修改，`pinned` 不影响 token 估算，所以预算与权威宿主报告仍一致。
- **工具目录**：对实际传给该 provider 的 `tools` 数组按序列化字节做内容寻址；哈希命中还要逐字节等于保存的 witness 才复用版本，哈希碰撞分配新版本。core/advanced/search/point.core/executor_only/routes/现场授权等变化改变目录字节时，版本随之改变。每轮 `prune_to(Tools, &[当前版本])`。
- **reader**：`readers = Readable::of(turn.source().slot())` 写进每个 `SegmentKey`，不同 reader 不共享条目；`slot >= 64` 判 ineligible，不放宽范围。
- **请求头与后缀不缓存**：model、effort、max_output、tool_choice、send_tools、tools 顺序/内容、suffix 文本/图片顺序都取本轮最终值。同一 model 名一份 `AssemblyCache`；模型限制由 `Parts.limits` 传入并在变化时 `reestimate`。`send_tools` 取**真实 transport 的声明** `ModelTransport::sends_tools(provider, model)`（内置 HTTP 返回实际 provider 策略，`ModelRouter` 转问实际 route 的 transport，`ScriptedTransport` 为 true），不从 `HostConfig` 猜测；未声明（`None`）判 ineligible。期望 wire 仍用同名临时 `ProviderConfig`（只设 `send_tools`，无 models/输出上限）经 `transport::build_body` 构造。
- **volatile 内容不进 key**：`round_notice` 的 clock/Grace 行在候选构造前已从 `parts` 剔除，对照的 `ModelRequest` 也取 `host::llm` 追加 notice 之前的权威请求；两侧都不含 notice。
- **整项字符串 content**：`history::edit_as` 产生的 `{"role":"user","content":"..."}` 由 `request_cache::item_cost`/`item_parts` 按一个文本 part 计数（与宿主 `item_of` 相同）；`recompute_full`/`naive` 同源，预算增量与全量一致。

保守判 ineligible（只计数并保留原路径）：protocol `instructions`（Compact/Symbols 的语法/续订提示不在缓存线格式中）、shared-dispatch 图片槽、audio 后缀、带 annotations 的图片、带 `detail` 提示的图片、显式空 `tools` 数组（缓存省略空目录，宿主会写 `[]`）、reader id ≥64、transport 未声明 `sends_tools`、`send_tools=false` 但目录非空。

测试：`kernel/tests/host_llm.rs` 末尾 `request_cache_shadow_*` 覆盖多轮 Functions 的 builds→hits 与 bytes+budget 全等（开/关影子在归一化 clock 后请求相同，clock 每轮不同）、Compact 指令轮不缓存不改输出、poison 后 mismatch→清缓存→下一轮恢复 matches 且权威请求正常发送、两个 reader 首批 `hits==0` 随后只复用自身、带 `pinned` 历史图在 provider 规范化后仍 matches、整项字符串历史（含 `#[cfg(feature = "sqlite")]` 下 `history::Archive::edit_as` 实产形态）matches、未声明工具策略的 `ManualTransport` 判 ineligible。`kernel/tests/request_cache.rs` 新增整项字符串 content 的增量/全量/naive/宿主 token 对照（及 sqlite 下 `edit_as` 形态）。`kernel/tests/transport.rs::sends_tools_reports_the_real_transport_policy_and_unknown_as_none` 直接覆盖 `ModelTransport::sends_tools` 默认 `None`、内置 `HttpTransport` 实际 true/false、`ScriptedTransport` 的 `Some(true)`、`ModelRouter` 委托实际 route transport 以及未声明 transport/未选路由为 `None`。

未做/风险：尚无快路径（候选字节不交给传输层，无性能收益）；HTTP 默认走 shared-dispatch，目前整轮判 ineligible，真实 HTTP 轮覆盖还需先表示槽位/URL 等价；`request_cache` 的 suffix 线格式不支持 detail/annotations/audio/instructions，要覆盖需扩展 `SuffixBlock`/布局并重跑字节等价测试；开启影子会在已见存活历史/工具目录上保留序列化的额外副本，属验证期成本。标签：完整测试证据仍需 Rust 测试窗。
