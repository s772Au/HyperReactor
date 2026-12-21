# 坐标空间契约（模型图像像素 ↔ 采集几何 ↔ 设备输入坐标）

本文是 `docs/ARCHITECTURE.md` 第 7 节的补充：一次采集涉及三个坐标空间，宿主按本文在它们之间换算。实现在 `kernel/src/adapter/geometry.rs`，协议字段见 `docs/ADAPTER-PROTOCOL.md`。设备像素比（DPR）不为 1 时本文同样成立。

## 1 三个空间

| 空间 | 是什么 | 谁在里面 |
|---|---|---|
| 图像像素（image px） | 模型看到的图像的像素。原点在图像左上角，x 向右、y 向下 | 模型给出的坐标；图像尺寸 `geometry.width × geometry.height` |
| 采集几何 | 这一帧图像实际是视口设备像素网格上的哪一块 | `capture` 响应的 `geometry` |
| 视口 CSS 像素（viewport CSS px） | 设备输入坐标。原点在视口左上角 | `capture.roi`、`act.at`、`act.from`、`candidates` 的 `x/y/w/h`、`scroll` 的 `dx,dy` |

要点：

- 设备输入坐标**始终**是视口 CSS 像素，与 DPR、缩放方式、是否裁剪无关。适配器不做换算。`act.from`（`drag` 的起点）与 `act.at`（终点）同属这个空间。
- 模型看到的图像是图像像素空间。device 缩放时图像尺寸约为 ROI × DPR，不是 ROI 的 CSS 尺寸。
- 换算只在宿主侧做，规则见第 3 节。

## 2 采集请求与响应

请求：

- `roi`：`{x, y, width, height}`，视口 CSS 像素的整数，左上角在 `(x, y)`，右、下边界不含（半开区间）。`null` 表示整个视口。
- `scale`：`css`（1 CSS 像素 = 1 图像像素）或 `device`（1 CSS 像素 = dpr 图像像素）。

响应带 `geometry`：

```json
"geometry": {
  "roi": {"x": 781, "y": 361, "width": 241, "height": 241},
  "origin_dev": {"x": 1172, "y": 542},
  "scale": "device", "dpr": 1.5,
  "width": 362, "height": 362,
  "viewport": {"w": 1280, "h": 720}
}
```

| 字段 | 含义 |
|---|---|
| `roi` | 请求的矩形，视口 CSS 像素 |
| `origin_dev` | 图像左上角对应的视口设备像素 |
| `scale` | 这一帧的缩放方式，与请求一致 |
| `dpr` | 采集时视口的设备像素比 |
| `width` / `height` | 图像的实际像素尺寸，与 `frame.w/h` 相同 |
| `viewport` | 采集时视口的 CSS 尺寸 |

宿主不靠猜：

- 没有 `geometry` 的采集响应（缺失或为 `null`）解码为 `None`。宿主不得凭 `scene` 或请求参数自己拼一个几何。
- `geometry` 与 `frame.w/h` 不一致、字段缺失或不可用（dpr 不大于 0、尺寸为 0、设备原点为负等）的响应，按协议错误处理：`error.code = protocol`。

### 2.1 适配器怎样对齐

浏览器截的是设备像素。设 `k = 1`（`css`）或 `dpr`（`device`）。

- Chrome 把裁剪框的起点按"最近取整（.5 向上）"对齐到设备像素，Playwright 在交给 Chrome 之前把裁剪框的宽高向下取整为整数 CSS 像素。因此一帧的设备原点是 `origin_dev = round(x·k)`、`round(y·k)`。
- 图像尺寸取图像头里的实际值，不靠推算。ROI 不贴视口边缘时它是 `round(w·k) × round(h·k)`；ROI 贴视口右、下边缘时 Chrome 把远端裁到视口表面，图像可能比 `round(w·k)` 短。实测：DPR 1.5、视口 1280×720、roi (1039, 0) 241×10 → 360 宽而不是 362；DPR 1.25、视口 1283×720、roi (1042, 0) 241×10 → 300 宽而不是 301；DPR 1.5、视口 1281×720、roi (1041, 0) 240×10 → 359 宽而不是 360。
- 适配器交给 Playwright 的裁剪框：起点 `(origin_dev − 0.25) / k`（`origin_dev` 为 0 时用请求值），宽高是整数 CSS 像素。起点落在目标设备像素内侧四分之一设备像素处，最近取整和向上取整都落在同一个设备像素上。`k = 1` 时裁剪框就是请求的 `roi`，与对齐前完全相同。
- 远端按上面的取整会够不到 ROI 最后一个 CSS 像素时，宽高加 1 CSS 像素（ROI 贴视口边缘时不加）。

因此图像与请求的 ROI 相比有三种情形，宿主用 `geometry` 判定（x 方向，y 同理）：

| 情形 | 判定 | 含义 |
|---|---|---|
| 左侧少显示 | `origin_dev.x / k > roi.x` | 图像起点晚于 ROI 左边缘不到一个设备像素。`k > 1` 时 ROI 第一个 CSS 像素仍至少有一个图像像素。取整向下时相反：`origin_dev.x / k < roi.x`，图像从 ROI 左侧多显示不到一个设备像素 |
| 右侧多显示 | `(origin_dev.x + width) / k > roi.x + roi.width` | 图像远端超出 ROI 右边缘：正常取整时不到一个设备像素；适配器为覆盖最后一个 CSS 像素加宽 1 CSS 像素时，可达约一个设备像素 |
| 远端少不到一个 CSS 像素 | `(origin_dev.x + width) / k < roi.x + roi.width` | 图像远端落在 ROI 右边缘之内。差额小于 `(k − 0.5) / k` 个 CSS 像素时，ROI 最后一个 CSS 像素仍至少有一个图像像素；差额更大时它可能没有图像像素 |

实测例子（单位 CSS 像素）：

- DPR 1.1，roi (783, 361) 240×241：左少 0.273，远端少 0.273。
- DPR 1.25，视口 1283×720，roi (1042, 0) 241×10 贴右边缘：远端少 0.600。
- DPR 1.5，视口 1280×720，roi (1039, 0) 241×10 贴右边缘：远端少 0.667。
- DPR 1.5，roi (781, 361) 241×241：左多 0.333，右多 0.667。

宿主只按 `geometry` 换算，不用 `roi` 的原点。

## 3 换算

设 `k = 1`（`scale = css`）或 `k = dpr`（`scale = device`）。

### 3.1 图像像素 → 视口 CSS 像素

`ImageGeometry::to_viewport(px, py)`。图像像素 `px` 是设备像素 `origin_dev + px`，覆盖 CSS 区间 `[(origin_dev + px) / k, (origin_dev + px + 1) / k)`；它的中心 `(origin_dev + px + 0.5) / k` 落在哪个 CSS 像素，就映射到哪个：

```
css_x = floor((origin_dev.x + px + 0.5) / k)
css_y = floor((origin_dev.y + py + 0.5) / k)
```

- 结果是整数，没有四舍五入；随后夹到视口 `[0, viewport − 1]`（见第 4 节）。
- `px` 带小数时取它所在的像素 `floor(px)`，再按上式换算。`k = 1` 时结果等于 `px`，这只对整数 `px` 成立；带小数时结果是 `floor(px)`。
- `k = 2` 时每个 CSS 像素对应两个设备像素：整屏 2560×1440 的 (2558, 1438) 和 (2559, 1439) 都映射到 (1279, 719)。
- `drag` 的起点与终点用同一个 `to_viewport` 换算：模型给出的起点图像像素换算后填 `from`，终点换算后填 `at`。`from` 不接受图像像素，也不由适配器换算。

### 3.2 视口 CSS 像素 → 图像像素

`ImageGeometry::from_viewport(x, y)`。视口点落在设备像素 `floor(css · k)` 上，它对应的图像像素是：

```
image_px_x = floor(css_x * k) - origin_dev.x
image_px_y = floor(css_y * k) - origin_dev.y
```

结果夹到图像 `[0, size − 1]`。这不是单值逆：

- 多个图像像素可以映射到同一个 CSS 像素，`from_viewport` 只返回该点正下方的那一个。
- `c·k` 的小数部分大于 0.5 时，`c` 正下方的设备像素的中心已经在下一个 CSS 像素里，`to_viewport(from_viewport(c))` 返回 `c − 1`。DPR 1.1 和 1.25 下这很常见：约一半（DPR 1.1，奇数 ROI 实测 49.8%、整屏 45.0%）和约四分之一（DPR 1.25，24.9% / 25.0%）的整数 CSS 像素换算回去低一格；DPR 1.5 和 2 下为 0。
- 图像起点可能比某点正下方的设备像素靠右一个设备像素。这时该点夹到图像第一个像素，而第一个像素换算回去是下一个 CSS 像素。
- 夹紧是静默的：视口里帧没覆盖到的点会被映射到边缘像素，不报错。需要区分"帧覆盖了这个点"和"帧没覆盖"时，调用方先用 `contains_viewport(x, y)` 判断。

### 3.3 例子

DPR 1.5，device 缩放，`roi` (781, 361) 241×241，`origin_dev` (1172, 542)，图像 362×362：

| 图像像素 | 计算 | 视口 CSS 像素 |
|---|---|---|
| (0, 0) | floor(1172.5 / 1.5) = 781；floor(542.5 / 1.5) = 361 | (781, 361) |
| (238, 88) | floor(1410.5 / 1.5) = 940；floor(630.5 / 1.5) = 420 | (940, 420) |
| (360, 360) | floor(1532.5 / 1.5) = 1021；floor(902.5 / 1.5) = 601 | (1021, 601)，ROI 内的最后一个 |
| (361, 361) | floor(1533.5 / 1.5) = 1022；floor(903.5 / 1.5) = 602 | (1022, 602)，超出 ROI 一个 CSS 像素，仍在视口内 |

整屏、DPR 2、device 缩放（图像 2560×1440）：最后一列与最后一行 (2559, 1439) → 2559.5 / 2 = 1279.75 → (1279, 719)，可以点。

## 4 越界与夹紧

图像是半开区间 `[0, width) × [0, height)`，视口是 `[0, viewport.w) × [0, viewport.h)`。

`to_viewport(px, py)`：

1. `px`、`py` 不是有限数 → `NotFinite`；
2. 像素不在图像内（`px < 0`、`px >= width`，y 同理）→ `OutsideImage`，不夹紧；
3. 换算结果夹到视口 `[0, viewport.w − 1] × [0, viewport.h − 1]`。这是唯一会夹紧的地方：ROI 贴视口右、下边缘且视口尺寸不是整数个设备像素时，图像最后一列、最后一行的中心会越过视口，夹到最后一列、最后一行。

`from_viewport(x, y)`：

1. 不是有限数 → `NotFinite`；
2. 点不在视口内 → `OutsideViewport`，不夹紧；
3. 结果夹到图像 `[0, width − 1] × [0, height − 1]`。

## 5 Rust 用法

```rust
use hyperreactor_kernel::adapter::{ActOp, ActRequest, GeometryError, ImageGeometry, Point};

fn click_at(
    geometry: &ImageGeometry,
    px: f64,
    py: f64,
    epoch: u64,
) -> Result<ActRequest, GeometryError> {
    let (x, y) = geometry.to_viewport(px, py)?;
    Ok(ActRequest::new(ActOp::Click, epoch).with_at(Point { x: f64::from(x), y: f64::from(y) }))
}
```

- 坐标起点的拖动：起点与终点各自换算，起点填 `from`，终点填 `at`；对象起点用 `with_object` 代替 `with_from`。

```rust
fn drag_from_to(
    geometry: &ImageGeometry,
    from_px: (f64, f64),
    to_px: (f64, f64),
    epoch: u64,
) -> Result<ActRequest, GeometryError> {
    let (fx, fy) = geometry.to_viewport(from_px.0, from_px.1)?;
    let (tx, ty) = geometry.to_viewport(to_px.0, to_px.1)?;
    Ok(ActRequest::new(ActOp::Drag, epoch)
        .with_from(Point { x: f64::from(fx), y: f64::from(fy) })
        .with_at(Point { x: f64::from(tx), y: f64::from(ty) }))
}
```

- `CaptureReply::geometry: Option<ImageGeometry>`：适配器报告了就用它，没报告就是 `None`。
- `ImageGeometry::new(roi, origin_dev_x, origin_dev_y, scale, dpr, width, height, viewport_w, viewport_h) -> Result<_, GeometryError>`：`roi` 是请求的矩形（`Rect`）；dpr 必须有限且大于 0；图像、ROI、视口的边长必须在 1..=i32::MAX；设备原点不能为负。
- `factor()` 是 k；`contains(px, py)` 判断图像像素是否在图像内；`contains_viewport(x, y)` 判断视口点正下方的设备像素是否在图像内。
- 其它访问器：`roi()`、`origin_dev()`、`scale()`、`dpr()`、`width()`、`height()`、`viewport_w()`、`viewport_h()`。

## 6 给模型的提示写法

每张图随附一行说明，写明图像的像素尺寸和坐标含义。模板：

```
图像 {width}×{height} 像素。坐标是图像像素：原点在图像左上角，x 向右、y 向下，
范围 x ∈ [0, {width})，y ∈ [0, {height})。点击时给出图像像素坐标，宿主换算成设备坐标。
```

例（device 缩放、DPR 1.5、整屏 1280×720 视口）：

```
图像 1920×1080 像素。坐标是图像像素：原点在图像左上角，x 向右、y 向下，范围 x ∈ [0, 1920)，y ∈ [0, 1080)。点击时给出图像像素坐标，宿主换算成设备坐标。
```

不要在提示里写"屏幕坐标""CSS 像素"，也不要让模型自己乘除 DPR；模型只需要知道图像尺寸和原点。`candidates` 的坐标是视口 CSS 像素；要把候选框画在图像上，宿主先用 `from_viewport` 换算成图像像素再告诉模型。

## 7 常见错误

| 错误 | 后果 | 正确做法 |
|---|---|---|
| 把图像像素当 CSS 像素直接点击 | DPR ≠ 1 时点偏（DPR 2 时偏到两倍远处，可能落在视口外被适配器拒绝）；裁剪时还差一个偏移 | 用 `to_viewport` 换算 |
| 用请求 `roi` 的原点换算 | 分数 DPR 下图像起点是 `origin_dev`，与 `roi.x/y` 差不到一个设备像素 | 用 `geometry.origin_dev` |
| 自己按 ROI × DPR 推算图像尺寸和原点 | Chrome 按最近取整对齐，不是向上取整；ROI × DPR 不是整数时与实际图像差一个像素 | 用 `geometry` 的 `origin_dev` 与 `width/height` |
| 自己写换算：除以 DPR 后四舍五入，或把越界结果夹到图像边缘 | 图像边缘不可点或点偏 | 用 `to_viewport`：按像素中心映射，只在视口边界夹紧 |
| 用 `scene.viewport.dpr` 代替 `geometry.dpr` | 采集与换算之间 DPR 变了就会错 | 用这一帧的 `geometry` |
| 把 `candidates` 的坐标当图像像素 | DPR ≠ 1 或有偏移时点偏 | 候选框是视口 CSS 像素；需要图像像素时用 `from_viewport` |
| 把 `drag` 的起点 `from` 留在图像像素空间 | DPR ≠ 1 或裁剪时起点偏到别处（可能落在视口外被 `out_of_viewport` 拒绝），拖动从错误的元素开始 | 起点与终点一样用 `to_viewport` 换算成视口 CSS 像素 |
| 把 `from_viewport` 当成 `to_viewport` 的逆 | 一个 CSS 像素对应多个图像像素；夹到边缘的点换回去不一定是同一个 CSS 像素 | 它返回点正下方的图像像素，不是单值逆（见 3.2） |

## 8 测试

- `kernel/src/adapter/geometry.rs` 的单元测试：DPR 1 / 1.5 / 2 × css / device × 整屏 / ROI 偏移 / 奇数原点与奇数尺寸，像素中心映射、最后一列与最后一行、视口边界夹紧、负坐标、图像外、极大值、非有限数、`from_viewport` 不是单值逆。
- `kernel/tests/adapter_geometry.rs`：同一张契约表经公共 API 再走一遍；`capture` 响应里的 `geometry` 经假适配器过线解码，以及不可用的几何被拒。
- `browser/adapter.test.mjs`：headless Chrome，DPR 1 / 1.5 / 2 各起一个适配器，核对 `scene.dpr`、图像尺寸、`geometry` 字段、候选坐标是视口 CSS 像素、换算后的 `click` 命中控件、换算后的坐标 `drag`（`from` 与 `at` 取自同一帧的图像像素）在起点按下、在终点松开、奇数 ROI 的图像尺寸与末像素换算，并断言不换算时点不中（DPR ≠ 1）。
