# 时间轴：帧缓冲与取样（T-V2）

本文描述 `kernel/src/media/timeline.rs` 的存储与取样规则、`kernel/src/media/codec.rs` 的帧编解码辅助，以及取样报告的格式。契约形状以 `docs/ARCHITECTURE.md` 第 3、10 节为准；本文只说明时间轴怎样执行它。

## 1. 约定

- **时间注入**：所有时间戳和 `now_us` 都由调用方传入（不变量 I5）。时间轴不读系统时钟。
- **时间单位**：帧时间戳和 `now_us` 是单调微秒（`u64`）；Feed 窗口用毫秒，`at_ms`、`range_ms` 有符号（`i64`，负值表示锚点之前），`max_age_ms`、`preroll_ms` 是时长（`u64`）。
- **锚点**：`select(feed, now)` 的锚点是 `now`；`select_for_deadline(deadline, feed, now)` 的锚点是 `deadline`；`select_at(feed, anchor, now)` 的锚点由调用方给出。
- **上界**：`at_ms`、`range_ms`、`preroll_ms` 以锚点为上界，锚点之后到达的帧不进入这次取样；`latest` 以 `now` 为上界，取最新可用。见第 5 节。
- **保留窗口**：`[now − retention_us, now]`，闭区间。帧可被取样当且仅当 `captured_us ≤ now` 且 `captured_us + retention_us ≥ now`。
- **不补造**：取不到的历史一律报告缺失，不合成帧、不重复使用一帧顶替两个时刻。

## 2. 存储（`Timeline`）

独立调用 `push` 时，时间轴直接接收 `StoredFrame` 的所有权。宿主的预卷和画面变化观察器将同一份只读帧交给时间轴和各自的读者。`stats().bytes` 只统计时间轴中各帧的像素或编码字节数。读者持有的引用不会自动 pin 帧。帧被淘汰或过期后，时间轴不再提供该帧，已有引用可保留底层内存。读取权限和时效检查照常执行。

| 接口 | 行为 |
|---|---|
| `Timeline::new(capacity_bytes, retention_us)` | 容量按字节计；保留窗口按微秒计 |
| `push(StoredFrame) -> PushOutcome` | 校验后按 `(captured_us, sequence, id)` 有序存入；放不下时从最旧的无 pin 帧开始淘汰；返回 `Stored { evicted }` 或 `Dropped(原因)` |
| `pin(id)` / `unpin(id)` / `pin_count(id)` | pin 计数。pinned 帧不因容量或过期被移除。未知 id 返回 false |
| `expire(now) -> Vec<u64>` | 移除无 pin 且早于保留窗口的帧，返回被移除的 id |
| `get(id)`、`frames()`、`pixels(id)` | 按 id 取帧；按时间顺序遍历；取 RGBA8 像素（`encoded` 时解码） |
| `set_viewport(geometry, dpr)` | 声明当前视口（物理像素）和设备像素比 |
| `scene()` | 当前场景 |
| `stats() -> Stats` | `frames`、`bytes`、`pinned`、`pushed`、`dropped`、`evicted`、`expired` |

`push` 拒绝四类帧并计入 `dropped`：

| `DropReason` | 含义 |
|---|---|
| `Invalid` | 宽或高为 0、无字节，或 `encoded == false` 时像素长度不是 `width × height × 4` |
| `TooLarge` | 单帧大于整个容量 |
| `DuplicateId` | 已存在同 id 的帧 |
| `AllPinned` | pinned 帧加上新帧超过容量，新帧放不进去 |

`push` 拒绝一帧时不淘汰任何已有帧；`AllPinned` 在淘汰前判定。淘汰只发生在 `push`；过期只发生在 `expire`。没调用 `expire` 时过期帧仍占容量，但取样按保留窗口过滤，不会被选中。

## 3. `FeedSpec` 与 `capture.feeds[i]` 的对应

| `capture.feeds[i]`（ARCHITECTURE §3） | `FeedSpec` | 时间轴里的作用 |
|---|---|---|
| `id` | `id: String` | 写进 `Selection.feed_id` |
| `roi{x,y,w,h}\|null` | `roi: Option<Roi>` | 帧的 `geometry` 必须与它完全相等；`null` 时用 `set_viewport` 声明的视口 |
| `scale(css\|device)` | `scale: Scale` | 参与匹配，见第 7 节 |
| `window.latest{count max_age_ms}` | `Window::Latest { count, max_age_ms }` | 取样窗口 |
| `window.at_ms` | `Window::AtMs { at_ms }` | 取样窗口 |
| `window.range_ms[a,b] fps` | `Window::RangeMs { range_ms, fps }` | 取样窗口 |
| `window.preroll_ms fps` | `Window::PrerollMs { preroll_ms, fps }` | 取样窗口 |
| `formats[]` | `formats: Vec<Format>` | 不参与匹配，交给编码任务 |
| `quality` | `quality: u8` | 不参与匹配，交给编码任务 |
| `detail(low\|high)` | `detail: Detail` | 不参与匹配，交给编码任务 |
| `max_frames` | `max_frames: Option<u32>` | 取样预算 |
| `max_bytes` | `max_bytes: Option<u64>` | 取样预算 |

`capture.budget{max_images max_bytes max_tokens}` 是 Trigger 级预算，跨 Feed 累计，由宿主执行，时间轴不处理。

`Format` 的九个取值与 ARCHITECTURE §10 的编码名一一对应：`raw`、`flow`、`rgb`、`rank`、`slit`、`boxes`、`glyph`、`trail`、`grid`。

`FeedSpec` 可以直接与 JSON 互转，字段名与上表一致，多余字段会被拒绝：

```json
{"id":"main","roi":{"x":0,"y":0,"w":640,"h":480},"scale":"css",
 "window":{"range_ms":[-1000,0],"fps":8.0},
 "formats":["raw","grid"],"quality":80,"detail":"high","max_frames":8,"max_bytes":1048576}
```

`window` 恰为下列四种之一：`{"latest":{"count":N,"max_age_ms":M}}`、`{"at_ms":T}`、`{"range_ms":[a,b],"fps":F}`、`{"preroll_ms":P,"fps":F}`。

`FeedSpec::validate()` 返回 `SpecError`：`InvalidFps`（fps 非有限或 ≤ 0）、`InvalidRange`（a > b）、`TooManyInstants`（请求的位置数超过 `MAX_INSTANTS`，只作提示，取样仍会截断执行）。

## 4. 取样规则

设"可用帧"为：当前场景、几何相等、scale 匹配、在保留窗口内、`captured_us ≤ now` 的帧。

### 4.1 `latest{count, max_age_ms}`

在可用帧里取年龄 `now − captured_us ≤ max_age_ms` 的最近 `count` 帧，按时间从旧到新返回。位置 `Latest { slot }` 中 slot 0 是最新一帧。

不足 `count` 时，剩余 slot 报告缺失，原因看"下一帧更老的同几何帧"。`count` 超过 `MAX_INSTANTS = 4096` 时只保留最新的 4096 个 slot，并置 `truncated`。

| 情况 | 原因 |
|---|---|
| 保留窗口内还有更老的帧（年龄超过 `max_age_ms`） | `TooOld` |
| 存储里还有更老的帧，但已早于保留窗口 | `OutOfRetention` |
| 当前场景没有该几何的帧，旧场景有 | `SceneChanged` |
| 没有任何该几何的帧 | `NoFrame` |
| `roi: null` 或 `scale: css` 而没有视口 | `ViewportUnknown` |

### 4.2 `at_ms`

目标时刻 `t = 锚点 + at_ms`。

| 情况 | 结果 |
|---|---|
| `t` 在取样上界之后（锚点或 `now`，见第 5 节） | 缺失，`NotYet` |
| `t < now − retention_us`（含时钟零点之前） | 缺失，`OutOfRetention`，不返回帧 |
| 有可用帧 | 取离 `t` 最近的一帧（距离相等取更早），`delta_us = captured_us − t` |
| 离 `t` 最近的同几何帧属于旧场景 | 缺失，`SceneChanged` |
| 没有可用帧 | 缺失，`NoFrame` / `SceneChanged` / `ViewportUnknown` |

`at_ms` 没有容差：只要目标在保留窗口内且有可用帧，就返回最近的一帧，实际时间差写在 `delta_us` 里，由调用方判断是否可接受。

### 4.3 `range_ms[a, b]` + `fps`

- 周期 `step = round(1 000 000 / fps)` 微秒。
- 理论时刻 `t_k = 锚点 + a·1000 + k·step`，`k = 0, 1, …`，直到不超过 `锚点 + b·1000`。两端都包含，所以时刻数是 `floor((b − a)·1000 / step) + 1`。
- 每个时刻取**半周期单元** `[t_k − step/2, t_k + step/2]` 内离 `t_k` 最近的可用帧；距离相等取更早的帧。
- 一帧只服务一个时刻，单元边界上的帧归较早的时刻。
- 单元内没有可用帧时：单元内有旧场景的帧 → `SceneChanged`；当前场景有该几何的帧 → `Gap`；当前场景没有该几何的帧 → `NoFrame` / `SceneChanged` / `ViewportUnknown`。
- `t_k` 在取样上界之后（锚点或 `now`，见第 5 节）→ `NotYet`；`t_k` 早于保留窗口 → `OutOfRetention`。
- 理论时刻超过 `MAX_INSTANTS = 4096` 时只保留最新的 4096 个，并置 `truncated`。

例：8 fps（125 ms）请求而来源只有 4 fps（250 ms）时，偶数时刻命中、奇数时刻报 `Gap`，实际帧率 4。

### 4.4 `preroll_ms` + `fps`

规则同 4.3，区间换成 `[deadline − preroll_ms, deadline]`，时刻从 deadline 往回按周期排：`t_k = deadline − k·step`，直到不早于 `deadline − preroll_ms`。deadline 本身总在被取样的时刻里。

- `select_for_deadline(deadline, feed, now)` 用于预卷：`now` 之前的时刻从历史里选帧，`now` 之后的时刻报告 `NotYet`。
- 到期限时再调用一次，得到完整窗口。`select(feed, now)` 等价于 `select_for_deadline(now, feed, now)`。
- `Selection` 借用时间轴。要 pin 预卷选中的帧，先取出 id，再 `pin`。

### 4.5 准备期取样 `select_prepared(feed, anchor, now)`（P1-F）

预卷在**期限之前**就要把块交给编码器，所以有第四个入口：`select_prepared(feed, anchor, now)`，`now < anchor`。规则与 `select_for_deadline` 完全相同，只有 `NotYet` 一条不同：

- **锚点及之前的时刻**（预卷网格的最后一个时刻就是锚点）不再仅因 `target > now` 就判 `NotYet`：照常在容差内找帧（网格是 ±半个帧周期，`at_ms` 是最近帧），找得到就用它，找不到才报 `NotYet`。预卷为锚点提前捕获的那一帧（`时刻 − min(lead_us, 半个帧周期)`）就是这样被服务的。
- **锚点之后的时刻**仍是 `NotYet`。
- **帧的可选范围不变**：历史窗口是 `captured_us ≤ min(anchor, now)`（`latest` 窗口不看锚点，仍是 `≤ now`）。锚点之后到达的帧永不进入，`now` 之后不存在的帧自然也不会。
- **已到达的时刻**（`target ≤ min(anchor, now)`）缺失原因不变：`OutOfRetention` / `SceneChanged` / `NoFrame` / `Gap` / `ViewportUnknown`。
- **还在未来的时刻**（`now < target ≤ anchor`）找不到容差内的帧时一律报 `NotYet`，先于“旧场景有帧”“没有帧”“缺口”的判断；`at_ms` 窗口仍先看最近帧属于哪个场景，旧场景的帧报 `SceneChanged`。这只影响缺失原因的标签，不影响哪些帧被准入。

`select_prepared` 走自己的一条取样路径；`select` / `select_at` / `select_for_deadline` 与它们共用的函数一字未改。宿主 `host/preroll.rs` 用 `select_prepared` 取样，并在窗口内全部时刻结算后立即提交编码（不再等 `now >= deadline`）。

## 5. 取样锚点

取样以“请求的锚点时刻”为界，而不是“现在”。

| 窗口 | 锚点 | 上界 | 含义 |
|---|---|---|---|
| `at_ms`、`range_ms`、`preroll_ms` | 调用方给出：`select` 是 `now`，`select_for_deadline` 是 `deadline`，`select_at` 是 `anchor` | `min(锚点, now)` | 到锚点时刻为止的画面。锚点之后到达的帧不进入这次取样 |
| `latest` | 无 | `now` | 最新可用。`select_for_deadline` 和 `select_at` 里的 `latest` 不看锚点，仍取 `now` 之前最新的帧 |

- **三个入口**：
  - `select(feed, now)`：锚点和上界都是 `now`，等价于 `select_at(feed, now, now)`。
  - `select_for_deadline(deadline, feed, now)`：锚点是 `deadline`，可以在未来。
  - `select_at(feed, anchor, now)`：锚点由调用方命名，规则与 `select_for_deadline` 相同。
  - `select_prepared(feed, anchor, now)`（4.5）：准备期取样，锚点及之前的时刻在 `now` 之前也找帧。
- **`Selection.bound_us`** 记录这次取样实际用的上界。选中的帧都满足 `captured_us ≤ bound_us`。
- **锚点之后的时刻**报告 `NotYet`，即使 `now` 已经过了这个时刻。例：100 ms 到期、150 ms 才调度，101–150 ms 的帧不会混入这次历史请求；`at_ms: +5` 这类落在锚点之后的时刻同样报 `NotYet`。
- **不借用**：锚点之前没有可用帧时，按原规则报 `Gap` / `NoFrame` / `SceneChanged`，不会改用锚点之后的帧。
- **保留窗口**仍按 `now` 计算（`OutOfRetention`），不随锚点变化。
- **锚点之后的帧**留给下一次请求；需要“此刻最新”的画面用 `latest`。
- `Window::is_historical()` 区分两类窗口：三种历史窗口为 `true`，`latest` 为 `false`。

对宿主的影响：`host/preroll.rs` 在窗口内全部时刻结算后调用 `select_prepared(feed, deadline, now)`。上界是 `min(deadline, now)`，`captured_us > deadline` 的迟到帧不进入该 block，对应时刻报 `Gap`（或 `NotYet`），并写进 `missing` 交给请求。

## 6. 请求观察器（只读，`observer.rs`）

`kernel/src/media/observer.rs` 记录一次请求里每个图像块的来源、几何、时间、编码、缺帧与截断标记，供测试和诊断使用。它不取样、不编码、不鉴权、不投递，也不读时间轴和内核：调用方把已完成的块交给它，它只做拷贝和查询。

| 类型 | 内容 |
|---|---|
| `Source` | `trigger`（Trigger 句柄）、`version`（配置版本）、`feed_id` |
| `Geometry` | `roi`（帧本身的物理像素区域）、`scale`、`dpr`、`pixels`（帧的像素尺寸）；块没有帧时整个 `geometry` 为 `None` |
| `Time` | `window`、`anchor_us`、`bound_us`、`now_us`、`frame_ids`、`frame_us`（从旧到新） |
| `Image` | `format`、`quality`、`detail`、`width`、`height`、`bytes` |
| `Block` | `source`、`geometry`、`time`、`scene`、`missing`、`truncated`、`images` |
| `Request` | `sequence`、`trigger`、`version`、`at_us`、`blocks` |

用法：

```rust
let selection = timeline.select_for_deadline(deadline, &feed, now);
let mut block = Block::from_selection(
    Source { trigger, version, feed_id: feed.id.clone() },
    &feed,
    &selection,
    timeline.device_pixel_ratio(),
);
for (format, image) in &images {
    block.add_image(&feed, *format, image);
}
observer.record(trigger, version, now, vec![block]);
```

记录是自有拷贝：之后到达的帧不会改变已记录的块。

| 查询 | 含义 |
|---|---|
| `by_trigger(h)`、`by_source(&s)`、`by_feed(id)` | 按来源 |
| `mismatched()` | 块的来源与它所在请求的 Trigger、版本不一致的块（串图） |
| `anchored_at(t)`、`with_frame_in(a, b)` | 按时间：锚点等于 `t` 的块；带有落在 `[a, b]` 内帧的块 |
| `by_roi(r)`、`within(r)`、`outside(r)` | 按几何：区域恰为 `r`；完全落在 `r` 内；不落在 `r` 内 |
| `exposed_outside(h, r)` | Trigger `h` 的块中，帧不落在 `r` 内的（小框读者看到了大框） |

`kernel/tests/media_sampling.rs` 用测试内的假请求组装器（查 `Rights::VIEW`、按期限取样、在工作线程编码、把完成的块交给观察器）验证：两个 Trigger 同号 Feed、不同 ROI 与权限，先后改 FPS、撤权、切场景、反序完成编码时，每个块的来源与几何都与请求它的 Trigger 一致；包含关系不把大框暴露给小框读者。

## 7. 隔离

| 维度 | 规则 |
|---|---|
| 场景 | 当前场景是按 `(captured_us, sequence, id)` 排序最新的**曾推入帧**的 `scene`（乱序推入、排序更早的帧不改变它；时间戳相同而 sequence 更小的迟到帧也算旧帧；最新帧后来被淘汰或过期也不回退，迟到旧帧不能夺回场景）。只有当前场景的帧可被选中；旧场景的帧留在缓冲里直到淘汰或过期 |
| 几何 | 帧的 `geometry` 必须与 Feed 的 ROI 完全相等；`roi: null` 用声明的视口。不裁剪、不借用别的 ROI |
| scale | `device`：像素尺寸等于几何尺寸。`css`：像素尺寸约等于几何尺寸 ÷ dpr（容差 1 个 CSS 像素），需要 `set_viewport` 提供 dpr。dpr 为 1 时两种 scale 的帧尺寸相同，无法区分，两者都能命中 |
| Feed 之间 | 取样不修改时间轴。同一帧可被多个 Feed 同时引用；帧只存一份，每个 `Selection` 里也只计一次字节 |

`StoredFrame` 没有 scale 字段，scale 只能由像素尺寸与几何推断。`dpr > 1` 时 CSS 帧的像素尺寸严格小于几何尺寸，两种 scale 互不命中。

## 8. 预算

预算作用在去重后的帧上（`frames`），截断时**保留最新的帧**：

1. `max_frames`：帧数超过时丢弃最旧的。
2. `max_bytes`：从最旧的帧开始丢，直到 `bytes ≤ max_bytes`。

被丢弃的位置在 `missing` 里报告 `Budget`，`truncated = true`。`actual_fps` 按截断后的帧计算。

## 9. 报告格式

```rust
pub struct Selection<'a> {
    pub feed_id: String,
    pub window: WindowKind,          // Latest | AtMs | RangeMs | PrerollMs
    pub anchor_us: u64,
    pub bound_us: u64,               // 取样上界：历史窗口是锚点，latest 是 now_us
    pub now_us: u64,
    pub scene: Option<u64>,          // 所有选中帧所属的场景
    pub requested_fps: Option<f64>,
    pub actual_fps: Option<f64>,     // (n − 1) / (最后 − 最先)，单位 fps；不足两帧或跨度为 0 时为 None
    pub frames: Vec<&'a StoredFrame>, // 去重后的选中帧，时间从旧到新
    pub actual_times: Vec<u64>,      // 与 frames 一一对应的 captured_us
    pub samples: Vec<Sample<'a>>,    // 每个命中位置一项（被预算截断的也在内，frame=None），从旧到新；缺失位置不产生 Sample，只在 missing
    pub missing: Vec<Missing>,       // 缺帧位置，按位置顺序；预算截断的位置也以 MissingReason::Budget 记录
    pub truncated: bool,
    pub bytes: usize,                // 去重后选中帧的存储字节数
}
```

- `Sample { position, frame: Option<&StoredFrame>, delta_us }`：`delta_us` 是 `captured_us − target_us`，`latest` 的 slot 和缺帧位置为 0。
- `Missing { position, reason }`。
- `Position`：
  - `Latest { slot }`：slot 0 为最新。
  - `Instant { index, target_us }`：`index` 是理论时刻在请求网格里的序号；`target_us` 是单调时钟上的微秒，负值表示时钟零点之前。
  - `Window`：整个窗口（规格无效时用）。
- `Selection::relative_times()` 返回各帧相对锚点的微秒（`i64`），用于标注顺序和时间。

| `MissingReason` | 含义 |
|---|---|
| `NoFrame` | 当前场景没有该几何和 scale 的帧 |
| `SceneChanged` | 该位置最近的帧属于旧场景，或该几何只有旧场景的帧 |
| `OutOfRetention` | 位置或帧早于保留窗口 |
| `NotYet` | 时刻在取样上界之后（历史窗口是锚点，`latest` 是 `now`），这次取样不收上界之后的帧 |
| `Gap` | 窗口内有帧，但这个时刻的半周期单元里没有 |
| `TooOld` | `latest` 的 slot 对应的帧超过 `max_age_ms` |
| `Budget` | 被 `max_frames` / `max_bytes` 截掉 |
| `InvalidSpec` | `fps` 或 `range_ms` 不可用 |
| `ViewportUnknown` | `roi: null` 或 `scale: css`，但时间轴没有视口或 dpr |

缺帧原因是按调用时存储里的帧判断的：过期帧在 `expire` 之前仍能区分 `OutOfRetention`，`expire` 之后与"从未有过帧"一样是 `NoFrame`。

给模型或日志的文本报告建议按位置顺序逐条输出，命中写实际相对时间，缺失写原因：

```
feed main: 8/9 frames, actual 8.00 fps (requested 8.00), truncated: no
  #1 -1000.000 ms
  #2  -875.000 ms  missing: gap
  ...
```

## 10. 帧编解码（`codec.rs`）

| 接口 | 行为 |
|---|---|
| `rgba8(&StoredFrame) -> Cow<[u8]>` | `encoded == false` 时借用像素；`encoded == true` 时解码为 RGBA8 |
| `frame_view(&StoredFrame, &[u8]) -> Option<FrameView>` | 用 `rgba8` 的结果构造 `FrameView` |
| `decode_jpeg` / `encode_jpeg` | 仅在 feature `browser-host` 下可用；否则返回 `CodecError::Unsupported` |

`CodecError`：`UnknownFrame`、`InvalidPixels`、`Unsupported`、`Decode(..)`、`Dimensions { declared, decoded }`、`Encode(..)`。解码前先核对 JPEG 头里的尺寸与帧声明的宽高，不一致直接报 `Dimensions`，不解码。

## 11. 测试

`kernel/tests/media_timeline.rs` 用 `testing::MockClock` 和测试内自建的合成帧源（匀速、突发、长时间空闲、场景切换、多 ROI、多 Feed 并发取样）。帧像素里带帧 id 和采集时刻，用来核对返回的像素确实属于选中的帧。相对时间断言的容差是 1 微秒。

`kernel/tests/media_sampling.rs` 覆盖取样锚点（100 ms 到期、150 ms 调度，逐帧比对）、动态 ROI、不同 FPS、场景切换、旧帧迟到、跨 Trigger 隔离、缺帧与截断标记，以及观察器的查询。

## 12. 已知限制

- `scale` 靠像素尺寸推断；dpr 为 1 时 CSS 与 device 帧不可区分。
- 没有声明视口时，`roi: null` 和 `scale: css` 的 Feed 全部报 `ViewportUnknown`。
- 窗口最多取 4096 个位置（理论时刻或 `latest` 的 slot），更长的窗口被截断并置 `truncated`。
- 过期帧要靠宿主调用 `expire` 才会腾出容量。
- `Format` 与编码任务的编码枚举名称相同、类型独立，集成时由宿主或契约层统一映射。
