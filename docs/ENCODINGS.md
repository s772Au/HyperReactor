# 视频转图像编码（ENCODINGS）

本文是 `kernel/src/media/encode.rs` 的规范说明：九种编码各自的算法、输入、输出、参数、标注规则、优缺点、适用场景和来源。实现与本文逐条对应。`kernel/tests/media_encode.rs` 用解析期望核对实现，并核对本文的参数表、字体表与 `EncodeParams::default()`、`FONT_5X7` 一致。

历史编号仅用于追溯设计选择，参数以实现与本页表格为准。

- P 编号指早期设计。
- A 与 U 编号指设计提议和使用需求。
- B3 指早期实现评审。
- `实现需要`：证据没有给出这个参数或常数，由实现者选定；理由写在该行。

## 0. 通用约定

### 0.1 接口

```rust
pub fn encode(request: &EncodeRequest<'_>) -> Result<EncodedImage, EncodeError>
pub struct EncodeRequest<'a> { frames: &'a [FrameView<'a>], format: Encoding, params: EncodeParams, events: &'a [InteractionEvent] }
pub struct EncodeParams { flow, rgb, rank, slit, boxes, glyph, trail, grid }   // 每种编码一个参数组，raw 没有参数
```

`encode` 是纯函数：不读时钟、不做 I/O、不分配帧以外的全局状态。只校验被请求编码的那一组参数，其余参数组不参与计算。

### 0.2 输入帧

- 像素紧密排列 RGBA8，行优先，`pixels.len() == width * height * 4`。
- 宽、高在 `1..=8192`（`MAX_DIMENSION`）；所有帧同尺寸。
- 帧按 `captured_us` 不减排列，最后一帧是“现在”。时间戳相等的帧允许存在。
- 编码名（`Encoding::parse`）严格匹配小写：`raw`、`flow`、`rgb`、`rank`、`slit`、`boxes`、`glyph`、`trail`、`grid`。
- 输出 alpha 恒为 255：所有把输入像素拷进输出的路径都把 alpha 置 255，不继承输入 alpha；只有 `raw` 原样保留输入 alpha。`encode_dump check-alpha` 用 alpha 为 0、7、255 和混合值的输入复核这一点。

**区分设备采集和模型输入。** 在启用 `browser-host` 的普通预采集路径上，`device.capture_format` 可选默认的 `jpeg` 或 `png`。浏览器的 `quality` 只用于 JPEG。时间线保存压缩字节，消费时再解码。PNG 标签与文件签名不一致时该次采集记为缺帧，其他有效采样仍可使用。PNG 解码只接受与声明尺寸一致的静态图，单边不超过 8192 像素，RGBA8 内容不超过 64 MiB。动画、截断数据和超限图像不能作为有效像素输入。下游按每个 feed 的格式和质量生成模型请求中的 JPEG 图像。选择 PNG 采集不会改变请求的媒体类型。

自定义设备同时提供 `geometry` 时，报告的图像宽高必须与 `frame.w`、`frame.h` 一致。比较的是图像像素数，保留 CSS 缩放和设备像素比的既有换算。尺寸冲突的采样不会进入时间线或发布给程序。

在 `kernel/` 中运行以下离线用例，依赖需已缓存。合成设备和内存传输覆盖采集、时间线、预处理和实际模型请求，不访问外部服务。

```sh
cargo test --offline --locked --test verify_video -- png_ all_nine_formats changing_declared_quality revoking_view
```

九种编码的用例以 10 fps 采样 400 ms，含两端共五帧，检查九张图的顺序、尺寸和标注。另有用例检查质量换档时丢弃旧块、撤销观察权限后停止采集，以及 PNG 正常读取和错误标签的处理。帧数与输出图数由窗口、采样率和编码共同决定。

### 0.3 最少帧数

| 编码 | 最少帧数 | 实际用到的帧 |
|---|---:|---|
| raw | 1 | 最后一帧 |
| glyph | 1 | 最后一帧（事件来自 `events`） |
| flow | 2 | 最后两帧 |
| rank | 2 | 最后 T 帧（T ≥ 2） |
| slit | 2 | 全部帧 |
| boxes | 2 | 全部相邻帧对 |
| rgb | 3 | 首、中、末 |
| trail | 3 | 最后三帧 |
| grid | 4 | 4 帧 |

帧数不足是错误而不是降级：采集不到的历史不补造，宿主应按 `Encoding::min_frames()` 取样。

### 0.4 错误

| 错误 | 条件 |
|---|---|
| `NoFrames` | `frames` 为空 |
| `TooFewFrames { format, needed, got }` | 帧数少于最少帧数；rank 的窗口 T 大于帧数时 `needed = T` |
| `InvalidFrame { index, reason }` | 宽高为 0、超过 8192，或 `pixels.len()` 不等于 `width * height * 4` |
| `SizeMismatch { index, expected, found }` | 第 `index` 帧的尺寸与第 0 帧不同 |
| `UnsortedFrames { index }` | 第 `index` 帧的 `captured_us` 早于前一帧 |
| `UnknownFormat(String)` | `Encoding::parse` 收到未知编码名 |
| `InvalidParam { name, reason }` | 参数越界，`name` 是 `组.字段` |

### 0.5 公共量

- 灰度：`Y = (77·R + 150·G + 29·B) >> 8`。
- 变化像素：两帧同一像素的灰度差 `> 18`（`DIFF_THRESHOLD`，P8）。
- 脏瓦片：把画面划成 32×32 瓦片（边缘瓦片按实际大小），瓦片内变化像素占比 `> 5%` 即 `changed * 20 > area` 时为脏（P8、P12、P13）。`flow` 固定用 32 px；`boxes` 的瓦片边长是参数。
- 像素坐标原点在左上角，x 向右、y 向下。标注的 bbox 是半开矩形 `(x, y, w, h)`：左、上含，右、下不含，并裁剪到图像内；裁剪后为空时 bbox 为 `None`。
- 标注里的相对时间 `+0.233s` 以请求的第一帧为 0；glyph 的事件时间以最后一帧为 0。
- 标注 label 的格式是约定的一部分，测试按它解析（`dx=+10`、`(32/32 blocks)` 等）。

### 0.6 文字与标签板

- 字体是 5×7 点阵（附录 A）：每个字形 5 个列字节，列内 bit 0 是最上一行；字符步进 6 px；ASCII 32–126 之外的字符画成 `?`。
- 文字宽 `text_width(s, scale) = (6·字符数 − 1)·scale`，高 `7·scale`。
- 标签板：先填黑底 `(0, 0, 0)`，尺寸 `(文字宽 + 4, 文字高 + 4)`，文字从 `(x + 2, y + 2)` 起画，颜色 `(255, 255, 255)`。
- 直线用整数 Bresenham，每个步进画一个像素，越界像素丢弃：

```text
dx = |x1 − x0|;  dy = −|y1 − y0|;  sx = x0 < x1 ? 1 : −1;  sy = y0 < y1 ? 1 : −1;  err = dx + dy
循环：画 (x0, y0)；若 (x0, y0) == (x1, y1) 结束；e2 = 2·err
      若 e2 ≥ dy：err += dy，x0 += sx
      若 e2 ≤ dx：err += dx，y0 += sy
```

### 0.7 标注

每张编码图都带 `annotations`。第一条是整幅原图区域（`base`），之后是叠加物。叠加物一律 `clickable: false`：箭头、框、图元、角标、切片带、残影都不是真实界面。

| kind | 含义 | clickable |
|---|---|---|
| `base` | 原图区域（rank 例外，见第 4 节） | true（rank 为 false） |
| `flow_arrow` | 一支光流箭头 | false |
| `change_box` | 叠加版式里的变化框 | false |
| `change_label` | 变化框编号标签 | false |
| `change_region` | 序列带版式里，变化框在主图上的位置 | true |
| `change_thumb` | 序列带里的缩略图 | false |
| `glyph_move` / `glyph_click` / `glyph_double_click` / `glyph_hover` / `glyph_key` / `glyph_text` / `glyph_voice` | 交互图元 | false |
| `slit_band` | 时间切片带 | false |
| `trail_ghost` | 一层残影的包围盒 | false |
| `scroll_guard` | 滚动保护箭头 | false |
| `grid_cell` | 拼图的一个子格（原图缩小；bbox 是拼图坐标，换算写在 label 里） | true |
| `grid_label` | 拼图角标 | false |

## 1. raw

- **算法**：原样复制最后一帧的全部像素，不做任何处理。
- **输入**：至少 1 帧。
- **输出**：与最后一帧同尺寸的 RGBA8 图，alpha 与输入相同。
- **参数**：无。
- **标注**：`base`，bbox 为整图，`clickable: true`，label 写明最后一帧的 `seq`、`captured_us` 和相对时间。
- **优点**：零损失，坐标与屏幕 1:1。
- **缺点**：不含任何时间信息。
- **适用场景**：静态支路，与动态编码并行发送（P118）。
- **来源**：U090（预卷帧）；A190（`latest` 之外的原始帧视图）；P118。

## 2. flow

稀疏光流箭头。

- **算法**：
  1. 取最后两帧：旧帧 `F_{n−2}`、新帧 `F_{n−1}`，各算灰度平面。
  2. 按 0.5 节算脏瓦片（32×32）。
  3. 格点：`x, y ∈ {m, m + step, m + 2·step, …}`，`m = match_radius_px + search_radius_px`，`step = grid_step_px`，并要求 `x + m < W`、`y + m < H`。只处理落在脏瓦片内的格点。
  4. 块匹配：窗口半径 `r = match_radius_px`，采样偏移取 `−m'..=m'` 内的偶数（`m' = 2·floor(r/2)`），采样点数 `N = (m' + 1)²`。代价 `C(dx, dy) = Σ |Y_prev[y + oy][x + ox] − Y_cur[y + oy + dy][x + ox + dx]|`，`(ox, oy)` 取上述偏移。
  5. 搜索 `dx, dy ∈ [−S, S]`（`S = search_radius_px`），顺序是 dy 外层、dx 内层，都从 −S 到 S。`best` 是最小代价（并列取扫描顺序里的第一个），`second` 是其余候选的最小代价，`idle = C(0, 0)`。
  6. 一个格点被接受当且仅当同时满足：
     - `idle ≥ (220·N + 24) / 25`
     - `best ≤ (480·N + 24) / 25`
     - `2·best < idle`
     - `second > best + (24·N + 24) / 25`
     - `dx² + dy² ≥ min_motion_px²`

     三个阈值都用整数除法。默认 5×5 采样（N = 25）时分别为 220、480、24。光流和滚动检测都在累计代价严格超过 `min(second, best + margin)` 时提前结束，其中 `margin = (24·N + 24) / 25`。两个上界在搜索中都只会降低。恰好落在差值门限上的次优匹配仍会使位移被判为不确定，无论哪个方向先被扫描。
  7. 选箭头：按 `dx² + dy²` 从大到小排序（并列取扫描顺序靠前者），保留前 `max_arrows` 个，再按扫描顺序绘制。
  8. 绘制（画在新帧上）：起点 `s = (x, y)` 是特征在旧帧里的位置，终点 `t = s + round_half_away(d · arrow_scale)`（四舍五入，.5 远离零），`v = t − s`；`v = (0, 0)` 的箭头不画。
     - 箭杆：`s → t` 的 Bresenham 直线，颜色 `(255, 80, 0)`。
     - 两翼：`t → t − (vx + vy, vy − vx) / 3` 和 `t → t − (vx − vy, vy + vx) / 3`，整数除法向零截断，同色。
     - 起点圆点：以 `s` 为中心、`dx² + dy² ≤ 4` 的像素，颜色 `(0, 255, 255)`。

     按扫描顺序逐支画（箭杆、两翼、圆点），后画的覆盖先画的。
- **输入**：至少 2 帧，只用最后两帧。
- **输出**：新帧原图 + 箭头。箭头长度是“每帧位移 × 比例”。label 里的 `dx`、`dy` 是测得的位移，速度 `v` 是 `|d| / Δt`，与 `arrow_scale` 无关；箭头的起止坐标才是缩放后画在图上的位置。
- **参数**：

| 参数 | 默认值 | 含义 | 来源 |
|---|---|---|---|
| `flow.grid_step_px` | `24` | 格点步长（像素） | 实现需要 |
| `flow.match_radius_px` | `4` | 匹配窗口半边长（像素），每 2 px 采样一次，范围 1–32 | 实现需要（沿用草稿的 9×9 窗口） |
| `flow.search_radius_px` | `15` | 每个方向搜索的最大位移（像素），最大 64 | 实现需要（沿用草稿值） |
| `flow.arrow_scale` | `1.0` | 箭头长度 = 位移 × 该比例，范围 (0, 16] | P110（长度代表瞬时速度）；比例本身是实现需要 |
| `flow.max_arrows` | `64` | 最多保留的箭头数（保留最长的），最大 4096 | 实现需要 |
| `flow.min_motion_px` | `2` | 位移小于该值的格点视为静止，最大 64 | 实现需要（沿用草稿值） |

- **标注**：`base`（可点击）；每支箭头一条 `flow_arrow`，bbox 是 `s` 与 `t` 的包围盒各向外扩 2 px 后裁剪，`clickable: false`，label 含起止坐标、测得的 `dx`、`dy`、`v=…px/s` 和 `scale=…`（所用比例）。
- **优点**：完全不糊字；方向和长度直接可读，VLM 读箭头的准确率高于读重影（P111）。
- **缺点**：只在有纹理的运动区域出箭头，纯色块匹配不唯一会被丢弃；位移超过 `search_radius_px` 的运动检测不到；每支箭头只代表一个格点的位移。
- **适用场景**：页面滚动、窗口拖拽、滑块调节，以及区分“正在移动”与“已经静止”（P112）。
- **来源**：P109–P112；A190（名称）；B3①。

## 3. rgb

RGB 三通道时间复用。

- **算法**：从 n 帧里取第 `0`、`floor(n / 2)`、`n − 1` 帧，各算灰度 `Y`，输出 `R = Y(0)`、`G = Y(floor(n / 2))`、`B = Y(n − 1)`，alpha 255。
- **输入**：至少 3 帧。
- **输出**：与输入同尺寸的图。静止区域 R = G = B，呈黑白灰；运动区域按时间顺序留下红 → 绿 → 蓝的色边（P116、P117）。
- **参数**：

| 参数 | 默认值 | 含义 | 来源 |
|---|---|---|---|
| `rgb.gray_weights` | `[77, 150, 29]` | R、G、B 的定点灰度权重，三者之和必须等于 256 | 实现需要（沿用草稿的定点灰度） |

- **标注**：只有 `base`（可点击），label 写明三个通道各取自哪一帧的什么时间。
- **优点**：文字无损，位置与屏幕 1:1，时间顺序锁在通道里；计算极快（P114）。
- **缺点**：丢失界面的语义颜色，分不清红色报错按钮和绿色确认按钮（P118）。
- **适用场景**：动态支路专用，与保留真彩的静态支路并行（P118）。
- **来源**：P113–P118；B3②。
- **偏离**：n > 3 时取首、中、末三帧，不是最后连续三帧；n = 3 时与证据的“连续 3 个时刻”一致。

## 4. rank

秩池化动态图。

- **算法**：窗口 T 帧（`rank.frames` 为 0 时取请求的全部帧，否则取最后 T 帧），按时间从早到晚的权重 `α_k`（k = 0..T−1）做加权和 `D = Σ α_k · I_k`（逐通道）。输出 `out = clamp(floor(128 + D · 2 / Σ|α_k| + 0.5), 0, 255)`，alpha 255。
  - `linear`：`α_k = 2k − T + 1`（整数，精确求和）。
  - `custom`：权重个数必须等于 T；必须有限、非递减、首项为负、末项为正，且 `|Σα| ≤ 1e-4`；按帧顺序用 f64 累加。
  - 两种方案都要求 `Σ|α_k| ≤ 8 000 000`。
- **输入**：至少 2 帧；T 帧。
- **输出**：与输入同尺寸的图。静止背景正负抵消成中性灰 128；移动物体的前沿（新出现的位置）亮，后沿（刚离开的位置）暗（P121）。
- **参数**：

| 参数 | 默认值 | 含义 | 来源 |
|---|---|---|---|
| `rank.frames` | `0` | 窗口帧数 T；0 表示全部帧，非 0 时至少 2 | 实现需要（摘要未给 T） |
| `rank.weights` | `linear` | 权重方案：`linear` 或 `custom`（自定义权重数组） | P120（单调递增、和为 0）；具体公式是实现需要 |

- **标注**：只有 `base`，`clickable: false`：整张图是合成的运动浮雕，没有可点击的原图区域；坐标仍与屏幕 1:1。
- **优点**：对极小的状态演变敏感，作为动态支路的辅助帧很高效（P122）。
- **缺点**：静止背景变成中性灰，看不到界面内容；运动物体内部是纹理噪声而不是轮廓。
- **适用场景**：加载进度条推进、波形跳动、按钮渐变高亮（P122）。
- **来源**：P119–P122（Bilen et al., CVPR）；B3③。

## 5. slit

时空狭缝切片带。

- **算法**：
  1. 活跃区域：所有相邻帧对里灰度差 `> 18` 的像素的包围盒（含边界）；没有任何变化时取整帧。
  2. 取线位置：`active_center` 取 `line_x = (left + right) / 2`、`line_y = (top + bottom) / 2`（整数除法）；`fixed(v)` 取 `line_x = min(v, W − 1)`、`line_y = min(v, H − 1)`。
  3. 时间槽：第 k 帧落在第 `c = floor((t_k − t_0) · sample_rate_hz / 1 000 000)` 列；`c ≥ band_px` 的帧不进带；同一列有多帧时取时间最晚的一帧；没有帧的列填洋红 `(255, 0, 255)`，不补造。
  4. `yt`：输出 `(W + band_px) × H`，左侧是新帧原图，带内像素 `(W + c, y) = F_k(y, line_x)`，时间从左到右。
  5. `xt`：输出 `W × (H + band_px)`，上方是新帧原图，带内像素 `(x, H + r) = F_k(line_y, x)`，时间从上到下。
- **输入**：至少 2 帧，全部帧参与。
- **输出**：新帧原图 + 一条切片带。水平直线表示静止；斜向条纹表示平滑滚动，斜率是每列的位移像素数；突然的断层表示页面跳转或弹窗弹出（P126–P128）。
- **参数**：

| 参数 | 默认值 | 含义 | 来源 |
|---|---|---|---|
| `slit.axis` | `yt` | `yt` 取竖直线、带在右侧；`xt` 取水平线、带在底部 | P124 |
| `slit.position` | `active_center` | `active_center` 取活跃区域中心；`fixed(v)` 取固定坐标 | P124（活跃区域中心）；`fixed` 是实现需要 |
| `slit.band_px` | `64` | 带宽（像素），每个采样 1 px，范围 1–512 | P124（48–64 px，取上限，沿用草稿） |
| `slit.sample_rate_hz` | `16` | 每秒采样数，范围 1–1000 | P124（16–30 次/秒，取下限） |

- **标注**：`base`（原图区域，可点击）；`slit_band`（带的 bbox，不可点击），label 写明方向、时间跨度、采样率、取线位置和缺帧列数。
- **优点**：只多占不到 5% 的画面面积，却能记录一段时间内的节奏变化（P129）。
- **缺点**：带宽固定时时间跨度是 `band_px / sample_rate_hz` 秒；帧数或帧率与它不匹配时会出现洋红空列；只记录一条线上的变化；`xt` 的时间只能从上到下。
- **适用场景**：判断页面卡死、加载转圈、滚动惯性（P129）。建议宿主把 `band_px` 设为采样帧数、`sample_rate_hz` 设为实际采样帧率，这样没有空列。
- **来源**：P123–P129；B3④。
- **偏离**：整条带用同一条线（全部相邻帧对变化包围盒的中心），不是每个采样时刻各自的活跃区域中心；X-T 带的时间从上到下（见缺点）。

## 6. boxes

编号变化框与时序序列带。

- **算法**：
  1. 时间窗：帧对 `(k − 1, k)` 的后一帧满足 `t_k ≥ t_last − window_ms · 1000` 才参与。
  2. 对每个帧对按 `tile_px` 瓦片算脏瓦片。`split_regions` 为真时取 8 邻域连通分量，每个分量一个框；为假时整个帧对一个框。框是分量瓦片的包围盒：`(l·tile, t·tile, min((r + 1)·tile, W), min((b + 1)·tile, H))`。
  3. 框按帧对顺序、同帧对内按分量行优先顺序排列，从 1 编号；多于 `max_boxes` 个时保留最后 `max_boxes` 个并重新编号。第 n 个框的样式是 `styles[(n − 1) % styles.len()]`。
  4. 叠加版式（`overlay`）：边框 2 px，画在框内。虚线：上、下边按 `(x − x0) / 4` 为偶数时画，左、右边按 `(y − y0) / 4` 为偶数时画，角点算横边。与已画框矩形完全相同的框每重复一次向内缩 2 px（放不下则不缩），保证两层边框都看得见。标签 `[n]`（黑底白字）依次尝试：框左上角外侧上方、左下角外侧下方、右上角外侧上方、右下角外侧下方、框内左上角；取第一个完全在图内且不与已放标签相交的候选，都不满足时用框内左上角。
  5. 序列带版式（`ribbon`）：输出 `W × (H + R)`，上方是新帧原图，下方是缩略图带。没有框时 `R = 0`；否则 `per_row = max(1, (W + 4) / (thumb + 4))`，`rows = ceil(N / per_row)`，`R = rows · (thumb + 4) + 4`。第 i 个缩略图左上角在 `(4 + (i % per_row) · (thumb + 4), H + 4 + (i / per_row) · (thumb + 4))`。裁剪是以框中心为中心、边长 `side = min(max(bw, bh), W, H)` 的正方形，左上角 `sx = clamp((x0 + x1) / 2 − side / 2, 0, W − side)`，`sy` 同理；取自帧对的后一帧 `F_k`；缩略图像素 `(u, v) = F_k(sy + v · side / thumb, sx + u · side / thumb)`。缩略图边框与叠加版式的边框画法相同（2 px，同样的虚线规则）；标签固定贴在缩略图左上角，不做叠加版式的候选位搜索。
- **输入**：至少 2 帧，全部相邻帧对参与。
- **输出**：叠加版式是新帧 + 编号框；序列带版式是新帧 + 下方缩略图带。
- **参数**：

| 参数 | 默认值 | 含义 | 来源 |
|---|---|---|---|
| `boxes.window_ms` | `1000` | 时间窗（毫秒），至少 1 | P131（过去 1 秒） |
| `boxes.styles` | `[dashed #FF5000, solid #FFE600, solid #00FFFF]` | 样式序列，按编号循环；不能为空 | P131（虚线 [1] → 黄色实线 [2] → 亮青色实线 [3]）；第一种的橙色是实现需要 |
| `boxes.layout` | `overlay` | `overlay` 叠加在主图上；`ribbon` 排成缩略序列带 | P131 |
| `boxes.split_regions` | `true` | 同一帧对的变化是否拆成多个连通区域 | 实现需要（B3⑤ 指出草稿缺多区域分割） |
| `boxes.max_boxes` | `12` | 最多保留的框数（保留最近的），范围 1–64 | 实现需要 |
| `boxes.tile_px` | `32` | 变化检测的瓦片边长，范围 8–256 | P8（32×32 瓦片） |
| `boxes.thumb_px` | `96` | 序列带缩略图边长，范围 16–512 | 实现需要 |

- **标注**：`base`（可点击）。叠加版式：每个框一条 `change_box`（画出的边框矩形）和一条 `change_label`（标签板），都不可点击。序列带版式：每个框一条 `change_region`（框在主图上的位置，可点击）、一条 `change_thumb` 和一条 `change_label`（不可点击）。
- **优点**：VLM 对 `[1] → [2] → [3]` 编号框有很强的先验，容易理清“先点了哪里、随后哪里弹出菜单”（P132）。
- **缺点**：框的粒度受瓦片限制，是 32 px 的整数倍；同一位置反复变化时旧框被新框盖住，只剩标签可见。
- **适用场景**：需要理清因果顺序的任务（P132）。
- **来源**：P130–P132；B3⑤。

## 7. glyph

交互图元与轨迹烘焙。

- **算法**：时间窗 `[max(0, T − window_ms · 1000), T]`，`T` 是最后一帧的 `captured_us`。事件先过滤再按 `at_us` 稳定排序：时间在窗内、对应类型开关打开、坐标在图内（语音事件不看坐标）。图元画在最后一帧上：
  - 鼠标移动：半径 2 的圆点（`dx² + dy² ≤ 4`），颜色 `(255, 168, 0)`；`age = T − at_us`，`fresh = 256 − floor(age · 256 / window)`，`alpha = 64 + floor(fresh · 191 / 256)`（最新 255，最旧 64）；混合 `out = (base · (256 − alpha) + color · alpha + 128) / 256`。越旧越淡。
  - 左键点击：单个实心红圈，`25 ≤ d² ≤ 49`，颜色 `(255, 0, 0)`。
  - 双击：两个同心红圈，`25 ≤ d² ≤ 49` 和 `100 ≤ d² ≤ 144`。
  - 悬停：以事件坐标为中心、半边长 12 的方框边线；沿边偏移 `(offset + 12) / 3` 为偶数时画（3 px 实、3 px 空）；颜色 `(0, 200, 60)`。
  - 键盘与文本：黑底白字角标。文本是 `[<键名>]` 或 `[type: <文本>]`；文本超过 24 个字符时取前 24 个并加 `...`；非 ASCII 字符画成 `?`。位置 `bx = x + 12`，若 `bx + 宽 > W` 则 `bx = max(0, x − 12 − 宽)`；`by = clamp(y − 5, 0, H − 高)`；与已放置的角标相交时下移到相交角标的下沿。从锚点 `(x, y)` 到角标上最近点画 1 px 白线；所有连接线先画，再画所有角标板。
  - 语音：画面顶边 3 px 细条，底色 `(48, 48, 48)`。每段语音 `[at, until]`（`until` 为空或 `≥ T` 表示进行中）：`x_start = floor((at − start) · W / window)`，`x_end = ceil((min(until, T) − start) · W / window)`，进行中时 `x_end = W`；至少 1 px；颜色 `(0, 220, 0)`。最右一列是白线，标出当前截帧时刻。绘制顺序：语音条的底色在所有图元之前铺好；语音段按事件时间顺序画；白线最后画。因此顶部 3 px 内更早的图元在非语音段仍然可见（叠在底色上），语音段会盖住它们。
- **输入**：至少 1 帧；`events` 里的 `InteractionEvent`。
- **输出**：最后一帧 + 图元。
- **参数**：

| 参数 | 默认值 | 含义 | 来源 |
|---|---|---|---|
| `glyph.window_ms` | `1000` | 时间窗（毫秒），至少 1 | 实现需要 |
| `glyph.show_move` | `true` | 是否画鼠标移动轨迹 | 实现需要（B3⑥ 可见性过滤） |
| `glyph.show_click` | `true` | 是否画点击与双击 | 实现需要（B3⑥） |
| `glyph.show_hover` | `true` | 是否画悬停虚线框 | 实现需要（B3⑥） |
| `glyph.show_keys` | `true` | 是否画键盘与文本角标 | 实现需要（B3⑥） |
| `glyph.show_voice` | `true` | 是否画语音活动条 | 实现需要（B3⑥） |

- **标注**：`base`（可点击）；每个图元一条 `glyph_*`（不可点击），label 写明事件、坐标和相对当前帧的时间。
- **优点**：把“用户刚刚做了什么”直接翻译成图上的注记，降低跨模态推理负担（P139）。
- **缺点**：依赖事件源提供准确的坐标和时间；角标只能显示 ASCII 字符；多个事件落在同一点时会互相遮挡（角标会下移堆叠）。
- **适用场景**：需要让模型理解用户或 Agent 自身刚刚的操作（P139）。
- **来源**：P133–P139；B3⑥。
- **宿主输入（W4.6）**：宿主把设备 `user_input`（左键、键盘等）与可信语音活动段（`Host::deliver` 的 voice 通道或 `Host::note_voice_activity`）按 VIEW、场景代际、Feed 的设备报告几何映射成图像像素后传入 `events`；ROI 外、其他场景、窗外与无权读者的事件不到编码器。没有指针记录的键盘事件锚定在视口原点 `(0,0)`（仅当帧包含该点）。详见 `docs/HOST.md` 预卷一节。

## 8. trail

残影衰减（运动历史图）与滚动保护。

- **算法**：
  1. 取最后三帧 `F_{t−2}`、`F_{t−1}`、`F_t`。
  2. 滚动保护先判定（见下）。触发时输出 `F_t` + 边缘方向箭头，不画残影。
  3. 未触发时逐像素、逐通道处理，输出从 `F_t` 开始：
     - 冷层：若 `max_c |F_{t−2} − F_t| > tau`，`out = (F_t · (256 − a2) + tint(F_{t−2}, cool) · a2 + 128) / 256`，`a2 = round(weight_t2 · 256)`。
     - 暖层：若 `max_c |F_{t−1} − F_t| > tau`，`out = (F_t · (256 − a1) + tint(F_{t−1}, warm) · a1 + 128) / 256`，`a1 = round(weight_t1 · 256)`。
     - 两层都以 `F_t` 为底，较新的暖层覆盖较旧的冷层。
     - `tint(V, T)_c = (V_c · (256 − s) + T_c · s + 128) / 256`，`s = round(tint_strength · 256)`。
     - 除法都是整数除法；条件取三个通道差的最大值。
  4. 滚动保护：格点 `x, y ∈ {8 + S, 8 + S + 64, …}`（`S = scroll_search_px`），要求 `x + 8 + S < W`、`y + 8 + S < H`。每个格点用 17×17 窗口（每 2 px 采样，81 个采样）只搜索竖直位移 `dy ∈ [−S, S]`（dx = 0），接受条件与 flow 相同（阈值按 81 缩放：713、1556、78），且 `|dy| ≥ 2`。先判 `F_{t−1} → F_t`，再判 `F_{t−2} → F_{t−1}`；某一步的“位移块数 / 格点总数 `> scroll_guard_ratio`”即触发，优先取后一步。上下位移抵消（Σdy = 0）或没有任何位移块时不触发。
  5. 箭头：方向 `dir` 是位移之和的符号（内容向下为正）；平均步长 `mean = Σ|dy| / 位移块数`；长度 `L = clamp(round(mean · scroll_arrow_gain), 24, max(24, H / 2))`，`half = L / 2`，`tip = H/2 + dir · half`，`tail = H/2 − dir · half`，`head = min(half, 24) · dir`，`base = tip − head`；中心 `x_c = W − 20`（W < 40 时取 W / 2）。箭杆：`y` 从 `tail` 起沿 `dir` 方向走 `2·half − |head|` 行（到 `base − dir` 为止，不含 `base`），`x ∈ [x_c − 3, x_c + 3]`；箭头：`y` 在 `base` 与 `tip` 之间（含），半宽 `9 · |tip − y| / |head|`。两者不重叠，每个像素只混合一次。颜色 `(0, 200, 255)`，按 `alpha = 179` 混合到 `F_t`。
- **输入**：至少 3 帧，只用最后三帧。
- **输出**：`F_t` + 残影，或 `F_t` + 方向箭头。
- **参数**：

| 参数 | 默认值 | 含义 | 来源 |
|---|---|---|---|
| `trail.tau` | `24` | 历史像素与当前像素的通道差超过它才叠残影，至少 1 | 实现需要（P93 未给数值） |
| `trail.weight_t2` | `0.18` | `F_{t−2}` 层的权重，范围 0–1 | P93 |
| `trail.weight_t1` | `0.35` | `F_{t−1}` 层的权重，范围 0–1 | P93 |
| `trail.tint_strength` | `0.15` | 历史像素向色偏靠拢的比例，范围 0–1 | 实现需要（P95–P96 只说“微弱”） |
| `trail.cool_tint` | `[0, 220, 255]` | `F_{t−2}` 层的冷青色偏 | P95（冷青色）；具体数值是实现需要 |
| `trail.warm_tint` | `[255, 176, 0]` | `F_{t−1}` 层的暖琥珀色偏 | P96（暖琥珀色）；具体数值是实现需要 |
| `trail.scroll_guard_ratio` | `0.35` | 竖直位移面积占比超过它就关闭残影，范围 (0, 1] | P98（35%–40%，取下限） |
| `trail.scroll_arrow_gain` | `12.0` | 箭头长度 = 平均步长 × 该系数 | 实现需要 |
| `trail.scroll_search_px` | `64` | 滚动保护搜索的最大竖直位移（像素），最大 256 | 实现需要 |

- **标注**：`base`（可点击）；每层残影一条 `trail_ghost`（该层残影像素的包围盒，不可点击），label 写明是哪一层和权重；触发保护时一条 `scroll_guard`（箭头包围盒，不可点击），label 写明方向、平均步长和位移块数。
- **优点**：静止文字保持清晰；冷暖色偏编码时间先后，方向不易看反（P94–P97）。
- **缺点**：残影覆盖处不是真实界面；大面积滚动时必须关掉残影，只剩一个箭头；帧太小时滚动保护没有格点。
- **适用场景**：短时间内的运动方向和轨迹：弹窗滑出、进度条推进、拖拽（P81）。
- **来源**：P79–P98；B3（残影草稿）。

## 9. grid

2×2 网格拼图。

- **算法**：从 n 帧里取第 `k · (n − 1) / 3` 帧（k = 0..3，整数除法；n = 4 时即 0、1、2、3）。单元格边长 `cell_w = max(1, floor(W · cell_scale + 0.5))`、`cell_h = max(1, floor(H · cell_scale + 0.5))`，输出 `(2·cell_w + gap_px) × (2·cell_h + gap_px)`，间隙为黑色。第 k 格的左上角在 `((k % 2) · (cell_w + gap), (k / 2) · (cell_h + gap))`，按行排列：#1 左上、#2 右上、#3 左下、#4 右下。格内像素 `(dx, dy)` 取所选帧的 `((dy · H) / cell_h, (dx · W) / cell_w)`（最近邻）。每格左上角贴黑底白字角标：`#1 0.00s`、`#2 +0.07s`……时间是相对第 1 格所选帧的秒数，保留两位小数；角标文字放大 `label_scale` 倍。
- **输入**：至少 4 帧。
- **输出**：2×2 拼图。
- **参数**：

| 参数 | 默认值 | 含义 | 来源 |
|---|---|---|---|
| `grid.cell_scale` | `0.5` | 单元格边长相对原帧的比例，范围 (0, 4] | 实现需要（P103–P104 的 256 / 650 px 单格由宿主按目标分辨率设定） |
| `grid.gap_px` | `2` | 单元格之间的黑色间隙（像素），最大 64 | 实现需要 |
| `grid.label_scale` | `2` | 角标字体的整数放大倍数，范围 1–4 | P101（高对比角标）；倍数是实现需要 |

- **标注**：每格一条 `grid_cell`（格矩形，可点击，label 含角标文字、帧 `seq`、`captured_us` 和格像素到原帧像素的换算 `(dx·W/cell_w, dy·H/cell_h)`）和一条 `grid_label`（角标板，不可点击）。拼图没有整幅 `base`。`grid_cell` 的 bbox 是拼图坐标，不是屏幕坐标，宿主换算时用 label 里的比例。
- **优点**：强制序号角标避免 VLM 按列优先误读时间顺序（P101）；两张拼图可以分别用低、高细节等级（P102–P104）。
- **缺点**：每格分辨率减半，小字可能看不清；只表达 4 个时刻。
- **适用场景**：1 秒内的 8 个宏帧压成两张 2×2 拼图（P100）。
- **来源**：P99–P104；B3（拼图草稿）。

## 10. 合成素材与 encode_dump

`encode::synthetic` 提供四类已知运动与交互的素材，测试和 `encode_dump` 共用（集成时可能并入 `crate::testing`）：

| 素材 | 内容 |
|---|---|
| `horizontal_motion` | 平坦背景 `(24, 28, 36)`，两条静止的噪声横条，一个 96 px 的噪声方块每帧水平移动 `step_px` |
| `vertical_scroll` | 整页噪声纹理每帧竖直滚动 `step_px`（正数向下） |
| `still` | 全部帧相同 |
| `pointer` | 640×360 界面：按钮在第 4 帧变蓝，提示框在第 6 帧出现，文本框光标在第 7 帧出现；每类事件各一个 |

`encode_dump` 把输入帧和编码输出写成 PPM（P6）：

```text
cargo run --offline --release --all-features --example encode_dump -- <format> <out_dir> [motion|scroll|scroll16|still|pointer] [variant]
cargo run --offline --release --all-features --example encode_dump -- bench [iterations] [scene]
cargo run --offline --release --all-features --example encode_dump -- check-alpha
```

- `<out_dir>` 使用操作系统的原生路径，Linux 下可以包含非 UTF-8 字节。写入当前目录请显式传入 `.`。空路径、无效场景或不匹配的变体会以状态码 2 退出，不创建输出目录。
- 写出 `in_NN.ppm`（输入帧，RGB）、`out.ppm`（输出，RGB）、`events.tsv`、`annotations.tsv`、`meta.txt`（含 `captured_us` 和参数）。PPM 不带 alpha，alpha 约定用 `check-alpha` 复核。
- 默认素材：flow / rgb / rank / trail / grid 用 `motion`（8 帧，33 333 µs）；slit 用 `scroll16`（64 帧，62 500 µs，16 Hz）；raw / boxes / glyph 用 `pointer`（10 帧，100 000 µs）。输入 640×360。
- `variant`：`boxes` 可选 `overlay` / `ribbon`，`slit` 可选 `yt` / `xt`。
- `bench [iterations] [scene]`：不写 `scene` 时每种编码用默认素材；写了 `scene` 时九种都用它。滚动素材固定 16 帧（1 秒，16 Hz），其余 8 帧，pointer 固定 10 帧。
- `check-alpha`：把输入 alpha 改成 0、7、255 和混合值后重新编码，逐格式打印输出 alpha 的最小值和最大值；非 `raw` 格式不是全 255 时退出码为 1。

## 11. 性能

没有硬性门槛，下面只是实测记录。

测试条件：Qualcomm Snapdragon X Elite（X1E78100，12 核）、Windows 11 26300、rustc 1.99.0，Release 构建；命令 `cargo run --offline --release --all-features --example encode_dump -- bench 20` 和 `… -- bench 20 scroll`。每档跑 20 次，表中是 `encode` 调用的均值和最小值（毫秒），不含合成帧的生成时间。测量时机器上有其他任务在跑，绝对值偏高：同一命令此前一次测量得到 rank 9.1 ms、slit 38.0 ms（1280×720 均值），本次是 20.5 ms 和 48.4 ms；独立复核在 55%–100% 负载下测得文档值的 1.0–2.1 倍。所以只比较同一张表内的相对关系。

表 1：默认素材（小块运动、指针交互、1 秒滚动切片）。

| 编码 | 素材 | 帧数 | 1280×720 均值 | 1280×720 最小 | 640×360 均值 | 640×360 最小 |
|---|---|---:|---:|---:|---:|---:|
| raw | pointer | 10 | 0.209 | 0.132 | 0.040 | 0.026 |
| flow | motion | 8 | 4.699 | 3.980 | 1.263 | 0.963 |
| rgb | motion | 8 | 4.685 | 4.104 | 1.095 | 0.993 |
| rank | motion | 8 | 20.468 | 19.078 | 5.470 | 4.682 |
| slit | scroll16 | 16 | 48.404 | 42.607 | 12.091 | 10.332 |
| boxes | pointer | 10 | 17.602 | 16.028 | 4.084 | 3.356 |
| glyph | pointer | 10 | 0.351 | 0.275 | 0.090 | 0.078 |
| trail | motion | 8 | 6.627 | 5.273 | 1.540 | 1.233 |
| grid | motion | 8 | 2.740 | 2.357 | 0.684 | 0.629 |

表 2：整页滚动素材（`scroll`，16 帧，每帧 12 px），九种编码都用它。

| 编码 | 素材 | 帧数 | 1280×720 均值 | 1280×720 最小 | 640×360 均值 | 640×360 最小 |
|---|---|---:|---:|---:|---:|---:|
| raw | scroll | 16 | 0.175 | 0.100 | 0.039 | 0.024 |
| flow | scroll | 16 | 27.423 | 25.047 | 6.771 | 5.531 |
| rgb | scroll | 16 | 3.913 | 3.191 | 1.065 | 0.893 |
| rank | scroll | 16 | 23.422 | 21.321 | 4.625 | 4.125 |
| slit | scroll | 16 | 41.480 | 38.169 | 10.247 | 9.357 |
| boxes | scroll | 16 | 27.424 | 25.529 | 6.863 | 6.276 |
| glyph | scroll | 16 | 0.302 | 0.225 | 0.219 | 0.191 |
| trail | scroll | 16 | 2.723 | 2.487 | 0.773 | 0.684 |
| grid | scroll | 16 | 2.722 | 2.320 | 1.171 | 0.889 |

怎么读这两张表：

- flow 的耗时与脏瓦片数成正比：小块运动时只有几十个脏瓦片，整页滚动时几乎全部是脏瓦片，1280×720 下从 4.7 ms 涨到 27.4 ms。P110 的 1.5–3 ms 只对前一种情况成立，而 P112 列的首要场景（页面滚动）属于后一种。
- boxes 的耗时与帧对数和脏瓦片数成正比，整页滚动时每对帧都产生一个全屏框。
- slit 和 rank 的耗时与帧数成正比。
- trail 在整页滚动时走滚动保护分支，只做块匹配和箭头绘制，所以反而更快。
- glyph 在 scroll 素材上没有事件，只拷贝底图。

## 附录 A　5×7 字体表

每行是 ASCII 码（十六进制）、冒号、5 个列字节（十六进制）。列内 bit 0 是最上一行。

```text
20: 00 00 00 00 00
21: 00 00 5F 00 00
22: 00 07 00 07 00
23: 14 7F 14 7F 14
24: 24 2A 7F 2A 12
25: 23 13 08 64 62
26: 36 49 55 22 50
27: 00 05 03 00 00
28: 00 1C 22 41 00
29: 00 41 22 1C 00
2A: 08 2A 1C 2A 08
2B: 08 08 3E 08 08
2C: 00 50 30 00 00
2D: 08 08 08 08 08
2E: 00 60 60 00 00
2F: 20 10 08 04 02
30: 3E 51 49 45 3E
31: 00 42 7F 40 00
32: 42 61 51 49 46
33: 21 41 45 4B 31
34: 18 14 12 7F 10
35: 27 45 45 45 39
36: 3C 4A 49 49 30
37: 01 71 09 05 03
38: 36 49 49 49 36
39: 06 49 49 29 1E
3A: 00 36 36 00 00
3B: 00 56 36 00 00
3C: 00 08 14 22 41
3D: 14 14 14 14 14
3E: 41 22 14 08 00
3F: 02 01 51 09 06
40: 32 49 79 41 3E
41: 7E 11 11 11 7E
42: 7F 49 49 49 36
43: 3E 41 41 41 22
44: 7F 41 41 22 1C
45: 7F 49 49 49 41
46: 7F 09 09 01 01
47: 3E 41 41 51 32
48: 7F 08 08 08 7F
49: 00 41 7F 41 00
4A: 20 40 41 3F 01
4B: 7F 08 14 22 41
4C: 7F 40 40 40 40
4D: 7F 02 04 02 7F
4E: 7F 04 08 10 7F
4F: 3E 41 41 41 3E
50: 7F 09 09 09 06
51: 3E 41 51 21 5E
52: 7F 09 19 29 46
53: 46 49 49 49 31
54: 01 01 7F 01 01
55: 3F 40 40 40 3F
56: 1F 20 40 20 1F
57: 7F 20 18 20 7F
58: 63 14 08 14 63
59: 03 04 78 04 03
5A: 61 51 49 45 43
5B: 00 00 7F 41 41
5C: 02 04 08 10 20
5D: 41 41 7F 00 00
5E: 04 02 01 02 04
5F: 40 40 40 40 40
60: 00 01 02 04 00
61: 20 54 54 54 78
62: 7F 48 44 44 38
63: 38 44 44 44 20
64: 38 44 44 48 7F
65: 38 54 54 54 18
66: 08 7E 09 01 02
67: 08 14 54 54 3C
68: 7F 08 04 04 78
69: 00 44 7D 40 00
6A: 20 40 44 3D 00
6B: 00 7F 10 28 44
6C: 00 41 7F 40 00
6D: 7C 04 18 04 78
6E: 7C 08 04 04 78
6F: 38 44 44 44 38
70: 7C 14 14 14 08
71: 08 14 14 18 7C
72: 7C 08 04 04 08
73: 48 54 54 54 20
74: 04 3F 44 40 20
75: 3C 40 40 20 7C
76: 1C 20 40 20 1C
77: 3C 40 30 40 3C
78: 44 28 10 28 44
79: 0C 50 50 50 3C
7A: 44 64 54 4C 44
7B: 00 08 36 41 00
7C: 00 00 7F 00 00
7D: 00 41 36 08 00
7E: 08 08 2A 1C 08
```

## 附录 B　Python 复核脚本

下面的脚本只用 numpy 重算 flow、rgb、rank、grid（默认参数），并与 `out.ppm` 逐像素比较。把它存成 `verify.py`，对 `encode_dump` 写出的目录运行：

```text
python verify.py <dump_dir> flow
python verify.py <dump_dir> rgb
python verify.py <dump_dir> rank
python verify.py <dump_dir> grid
```

```python
"""Recompute flow / rgb / rank / grid from the PPM files written by `encode_dump`
and compare with `out.ppm`. Default parameters only. Usage:
    python verify.py <dump_dir> <flow|rgb|rank|grid>
"""
import glob
import os
import re
import sys

import numpy as np

FONT_HEX = "000000000000005F00000007000700147F147F14242A7F2A12231308646236495522500005030000001C2241000041221C00082A1C2A0808083E080800503000000808080808006060000020100804023E5149453E00427F400042615149462141454B311814127F1027454545393C4A49493001710905033649494936064949291E003636000000563600000008142241141414141441221408000201510906324979413E7E1111117E7F494949363E414141227F4141221C7F494949417F090901013E414151327F0808087F00417F41002040413F017F081422417F404040407F0204027F7F0408107F3E4141413E7F090909063E4151215E7F09192946464949493101017F01013F4040403F1F2040201F7F2018207F63140814630304780403615149454300007F4141020408102041417F000004020102044040404040000102040020545454787F484444383844444420384444487F3854545418087E090102081454543C7F0804047800447D40002040443D00007F10284400417F40007C041804787C0804047838444444387C14141408081414187C7C080404084854545420043F4440203C4040207C1C2040201C3C4030403C44281028440C5050503C4464544C44000836410000007F0000004136080008082A1C08"


def read_ppm(path):
    with open(path, "rb") as f:
        data = f.read()
    pos, tokens = 0, []
    while len(tokens) < 4:
        while data[pos:pos + 1].isspace():
            pos += 1
        start = pos
        while not data[pos:pos + 1].isspace():
            pos += 1
        tokens.append(data[start:pos])
    assert tokens[0] == b"P6" and tokens[3] == b"255", tokens
    w, h = int(tokens[1]), int(tokens[2])
    pos += 1
    return np.frombuffer(data, np.uint8, w * h * 3, pos).reshape(h, w, 3)


def load(dump):
    frames = [read_ppm(p) for p in sorted(glob.glob(os.path.join(dump, "in_*.ppm")))]
    out = read_ppm(os.path.join(dump, "out.ppm"))
    with open(os.path.join(dump, "meta.txt"), encoding="utf-8") as f:
        meta = f.read()
    times = [int(v) for v in re.search(r"captured_us: \[([^\]]*)\]", meta).group(1).split(",")]
    return frames, out, times


def gray(img):
    r, g, b = (img[..., i].astype(np.uint32) for i in range(3))
    return ((77 * r + 150 * g + 29 * b) >> 8).astype(np.uint8)


def expect_rgb(frames):
    n = len(frames)
    picks = [0, n // 2, n - 1]
    return np.stack([gray(frames[k]) for k in picks], axis=-1)


def expect_rank(frames):
    n = len(frames)
    alphas = np.array([2 * k - n + 1 for k in range(n)], dtype=np.float64)
    norm = np.abs(alphas).sum()
    total = np.zeros(frames[0].shape, dtype=np.float64)
    for alpha, frame in zip(alphas, frames):
        total += alpha * frame.astype(np.float64)
    return np.clip(np.floor(128.0 + total * 2.0 / norm + 0.5), 0, 255).astype(np.uint8)


def draw_text(img, x, y, text, scale):
    font = np.frombuffer(bytes.fromhex(FONT_HEX), np.uint8).reshape(95, 5)
    for i, ch in enumerate(text):
        code = ord(ch) if 32 <= ord(ch) <= 126 else ord("?")
        gx = x + i * 6 * scale
        for col in range(5):
            for row in range(7):
                if font[code - 32, col] & (1 << row):
                    img[y + row * scale:y + (row + 1) * scale, gx + col * scale:gx + (col + 1) * scale] = 255


def expect_grid(frames, times):
    n = len(frames)
    h, w = frames[0].shape[:2]
    cell_w, cell_h, gap, scale = max(1, int(np.floor(w * 0.5 + 0.5))), max(1, int(np.floor(h * 0.5 + 0.5))), 2, 2
    out = np.zeros((2 * cell_h + gap, 2 * cell_w + gap, 3), np.uint8)
    picks = [k * (n - 1) // 3 for k in range(4)]
    ys = (np.arange(cell_h) * h) // cell_h
    xs = (np.arange(cell_w) * w) // cell_w
    for k, index in enumerate(picks):
        ox, oy = (k % 2) * (cell_w + gap), (k // 2) * (cell_h + gap)
        out[oy:oy + cell_h, ox:ox + cell_w] = frames[index][np.ix_(ys, xs)]
        seconds = (times[index] - times[picks[0]]) / 1e6
        text = "#1 %.2fs" % seconds if k == 0 else "#%d +%.2fs" % (k + 1, seconds)
        width, height = (len(text) * 6 - 1) * scale, 7 * scale
        out[oy:oy + height + 4, ox:ox + width + 4] = 0
        draw_text(out, ox + 2, oy + 2, text, scale)
    return out


def line(img, x0, y0, x1, y1, color):
    h, w = img.shape[:2]
    dx, dy = abs(x1 - x0), -abs(y1 - y0)
    sx, sy = (1 if x0 < x1 else -1), (1 if y0 < y1 else -1)
    err = dx + dy
    while True:
        if 0 <= x0 < w and 0 <= y0 < h:
            img[y0, x0] = color
        if x0 == x1 and y0 == y1:
            break
        e2 = 2 * err
        if e2 >= dy:
            err += dy
            x0 += sx
        if e2 <= dx:
            err += dx
            y0 += sy


def trunc_div(a, b):
    """Integer division that truncates toward zero."""
    return -((-a) // b) if (a < 0) ^ (b < 0) else a // b


def half_away(v):
    return int(np.floor(abs(v) + 0.5)) * (1 if v >= 0 else -1)


def expect_flow(frames):
    prev, cur = gray(frames[-2]).astype(np.int32), gray(frames[-1]).astype(np.int32)
    h, w = prev.shape
    tile, radius, search, step = 32, 4, 15, 24
    m = (radius // 2) * 2
    offsets = np.arange(-m, m + 1, 2)
    changed = np.abs(prev - cur) > 18
    dirty = np.zeros(((h + tile - 1) // tile, (w + tile - 1) // tile), bool)
    for ty in range(dirty.shape[0]):
        for tx in range(dirty.shape[1]):
            cell = changed[ty * tile:(ty + 1) * tile, tx * tile:(tx + 1) * tile]
            dirty[ty, tx] = cell.sum() * 20 > cell.size
    margin = radius + search
    found = []
    if w > 2 * margin and h > 2 * margin:
        for y in range(margin, h - margin, step):
            for x in range(margin, w - margin, step):
                if not dirty[y // tile, x // tile]:
                    continue
                patch = prev[np.ix_(y + offsets, x + offsets)]
                region = cur[y - m - search:y + m + search + 1, x - m - search:x + m + search + 1]
                windows = np.lib.stride_tricks.sliding_window_view(region, (2 * m + 1, 2 * m + 1))
                # Window axes start at the window's top-left, so offset o sits at index m + o.
                sample = m + offsets
                costs = np.abs(windows[:, :, sample][:, :, :, sample] - patch).sum(axis=(2, 3))
                idle = int(costs[search, search])
                if idle < 220:
                    continue
                flat = costs.ravel()  # dy outer, dx inner
                best_index = int(np.argmin(flat))
                best = int(flat[best_index])
                second = int(np.partition(flat, 1)[1])
                if not (best <= 480 and best * 2 < idle and second > best + 24):
                    continue
                dx, dy = best_index % (2 * search + 1) - search, best_index // (2 * search + 1) - search
                if dx * dx + dy * dy < 4:
                    continue
                found.append((len(found), x, y, dx, dy))
    ranked = sorted(range(len(found)), key=lambda i: (-(found[i][3] ** 2 + found[i][4] ** 2), found[i][0]))[:64]
    ranked.sort()
    out = frames[-1].copy()
    for i in ranked:
        _, x, y, dx, dy = found[i]
        tx, ty = x + half_away(dx * 1.0), y + half_away(dy * 1.0)
        vx, vy = tx - x, ty - y
        if vx == 0 and vy == 0:
            continue
        line(out, x, y, tx, ty, (255, 80, 0))
        line(out, tx, ty, tx - trunc_div(vx + vy, 3), ty - trunc_div(vy - vx, 3), (255, 80, 0))
        line(out, tx, ty, tx - trunc_div(vx - vy, 3), ty - trunc_div(vy + vx, 3), (255, 80, 0))
        for oy in range(-2, 3):
            for ox in range(-2, 3):
                if ox * ox + oy * oy <= 4 and 0 <= x + ox < w and 0 <= y + oy < h:
                    out[y + oy, x + ox] = (0, 255, 255)
    return out


def main():
    dump, name = sys.argv[1], sys.argv[2]
    frames, out, times = load(dump)
    if name == "flow":
        expected = expect_flow(frames)
    elif name == "rgb":
        expected = expect_rgb(frames)
    elif name == "rank":
        expected = expect_rank(frames)
    elif name == "grid":
        expected = expect_grid(frames, times)
    else:
        raise SystemExit("unknown format " + name)
    if expected.shape != out.shape:
        raise SystemExit("shape mismatch: expected %s, got %s" % (expected.shape, out.shape))
    diff = np.abs(expected.astype(np.int16) - out.astype(np.int16))
    print("%s: %d px differ, max |diff| = %d" % (name, int((diff.max(axis=2) > 0).sum()), int(diff.max())))
    raise SystemExit(0 if diff.max() == 0 else 1)


if __name__ == "__main__":
    main()
```

脚本对 flow 做的事与第 2 节一一对应：脏瓦片 → 格点 → 穷举块匹配（`sliding_window_view` 一次取出全部 `(dx, dy)` 的代价）→ 选箭头 → 画箭杆、两翼、圆点。`costs[i, j]` 对应 `dy = i − S`、`dx = j − S`。
