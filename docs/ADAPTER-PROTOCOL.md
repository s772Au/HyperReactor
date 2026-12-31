# 设备适配协议（Rust 内核 ↔ 适配器）

本文是 `docs/ARCHITECTURE.md` 第 7 节的实现说明：消息表、字段、错误码、时钟换算、紧停语义、不确定状态的处理，以及与旧 `browser/bridge.mjs` 的差异。实现有两处：Rust 侧 `kernel/src/adapter/`（`Device` trait、NDJSON 编解码、stdio 适配器）和 Node 侧 `browser/adapter.mjs`（Playwright）。

权限、时效、最终验证由内核判定；适配器只执行并回执。

## 1 传输

- 适配器是子进程，stdin/stdout 上**一行一个 JSON 对象**（NDJSON）。stdout 上只有协议消息，诊断走 `log` 或 stderr。
- 协议标识：`hyperreactor-adapter/1`，在 `hello` 里交换。
- 请求与响应用 `id`（u64，从 1 递增）关联。请求带 `id`，响应回带同一个 `id`。主动消息（`event`、`estop`、`log`）没有 `id`。
- `estop` 与 `cancel` 优先处理，不排在普通请求后面（见第 6 节）。
- 帧数据用 base64（标准字母表，带填充）。后续可换二进制侧信道。
- 未知字段一律忽略。未知消息类型记日志，不崩溃。无法解析的行记日志后跳过。

随附浏览器适配器的默认倍率仅适用于固定视口。`--viewport native` 使用浏览器报告的实际尺寸和倍率，与 `--device-scale-factor` 同时指定时会在启动浏览器前报错退出。

浏览器适配器的启动参数：`--url <url>`（必填）、`--headless`、`--user-data-dir <dir>`（持久化 profile）、`--viewport <WxH|native>`（默认 1280x720）、`--device-scale-factor <n>`（默认 1）、`--channel <name>`（默认 `chrome`；`msedge` 使用已安装的 Microsoft Edge）。省略 `--user-data-dir` 使用临时配置。显式传入 `--channel` 或 `--user-data-dir` 时，空字符串和纯空白值会在启动浏览器前被拒绝。实际启动的引擎见 `hello` 的 `caps.engine`。

Linux 上可显式指定 `--channel system-chromium`，或在宿主配置中设置 `"device": {"channel": "system-chromium"}`，使用系统安装的 `/usr/bin/chromium`。临时和持久化 profile 都支持该选项。其他通道仍由 Playwright 解析。`chromium` 指 Playwright 管理的浏览器。启动失败时不会自动切换浏览器。

## 2 消息表

Rust → 适配器：

| 类型 | 请求 | 响应 |
|---|---|---|
| `hello` | `{protocol, clock_ns}` | `{caps, clock_ns}`；可重复发送，每次都回 |
| `scene` | `{}` | `{url, title, foreground, visible, viewport{w,h,dpr}, epoch, revision}` |
| `capture` | `{roi|null, scale, format, quality, caret}` | `{frame{w,h,format,bytes}, geometry, started_ns, finished_ns}` |
| `candidates` | `{roi|null}` | `{items[{object_id, kind, label, x, y, w, h, selected, generation}], epoch, revision, captured_ns, viewport{w,h,dpr}, roi{x,y,width,height}|null}` |
| `act` | `{op, at|null, from|null, object_id, text, button, hold_ms, count, epoch, revision|null, ttl_ms, window|null, restore}` | `{status(applied\|rejected\|uncertain), detail, code, started_ns, finished_ns}` |
| `release` | `{keys[], buttons[]}` | `{released[]}` |
| `eval` | `{expr, args}`（受限 DOM 查询） | `{value}` |
| `cancel` | `{ids[]}` | `{cancelled[]}` |
| `bye` | `{}` | `{}`，然后适配器退出 |
| `estop` | `{reason}` | 无（单向，不等回复） |

适配器 → Rust 的主动消息：

| 类型 | 字段 |
|---|---|
| `event` | `kind: scene\|dialog\|console\|user_input\|navigation\|mutation`，其余字段随 kind 而定；所有事件都带当前 `epoch` 与 `revision` |
| `estop` | `reason` |
| `log` | `level: debug\|info\|warn\|error`，`msg` |

`estop` 两个方向同形，都没有 `id`。

响应可以带错误信封 `error: {code, message}`，表示该请求没有产生结果（`act` 除外，见第 4 节）。

`console` 事件的 `level` 是 Chromium 的取值（`log`、`warning`、`error` 等），与 `log` 消息的 `debug|info|warn|error` 不同。

## 3 字段

**坐标空间**

- 设备输入坐标始终是**视口 CSS 像素**：`act.at`、`act.from`、`candidates` 的 `x/y/w/h`、`scroll` 的 `dx,dy`、采集请求的 `roi`。与设备像素比、缩放方式、是否裁剪无关；适配器不做换算。
- 模型看到的图像是**图像像素**空间：原点在图像左上角，尺寸是 `geometry.width × geometry.height`。
- 两者之间的换算只在宿主侧做：`css = floor((origin_dev + px + 0.5) / k)`，`k` 为 1（`css`）或 `dpr`（`device`），即图像像素 `px`（视口设备像素 `origin_dev + px`）映射到包含其中心的 CSS 像素，结果夹到视口 `[0, viewport−1]`；越界和给模型的提示写法见 `docs/COORDINATES.md`。

**scene**

- `foreground` 取自 `document.hasFocus()`。`visible` 要求文档可见且视口坐标可用。视口为空、手势缩放或可视视口相对布局视口有偏移时，适配器报告不可见并拒绝坐标和对象动作、按住鼠标按钮、截图与候选查询。失效和恢复都会推进代次。普通页面缩放按实际 DPR 处理，滚动条和页面滚动不影响坐标可用性。释放和急停不依赖视口。
- 浏览器收到主帧导航或新文档信号后，先发新场景的 `scene` 和待发的 `navigation`，再按顺序报告该文档的 `user_input`。过渡期间最多暂存前 64 条输入，从首条起最多等待 2.5 秒。再次收到导航或新文档信号、隔离上下文改变、读场景失败或超时都会丢弃暂存输入，即使两次信号的 URL 相同。隔离快照的 URL 与主帧或待发导航不一致时，本次读场景失败。
- 文档 URL 与视口都已确认时直接报告输入。缩放或调整尺寸后，适配器只报告与当前文档、视口宽高、DPR 和映射状态一致的输入，暂存输入也要核对，无法确认归属的输入直接丢弃。可用 `node --test browser/adapter-scene.test.mjs` 在无浏览器环境复验。
- `epoch`：场景代际。URL、标题、焦点、可见性、视口尺寸任一变化就加一，并发出一条 `event{kind:"scene"}`。**主帧的新文档/导航（包括同 URL reload、同 URL 新文档和同文档 history 导航）也总是加一**，即使 URL、标题、焦点、可见性和视口全部相同：适配器在主帧 `framenavigated` 与每个新文档的 init 信号置一个 forced 标记，下一次 syncScene 强制 `epoch++`/`revision++`，然后才发出带新 epoch/revision 的 `event{kind:"navigation", url}` 和 `scene`。旧文档的 `act.epoch` 因此在新文档上必然 `epoch_mismatch`。
- `revision`：每次可观察的变化加一，除 epoch 的变化外还包括 DOM 变更（MutationObserver，50 ms 合并）。用来判断"上次取样之后页面动过没有"。DOM 变更只推进 revision，不改变 epoch；适配器随即发一条 `event{kind:"mutation", epoch, revision}`（同一 epoch、新 revision）。**标题也是 DOM mutation 与隔离 world/batch-keyed revision credit**：初始化 observer 与状态只在 CDP 创建的 **`hr-isolated` isolated world** 中运行，闭包私有保存 `dirty`/`domEpoch`/own-counter；通过仅暴露在该 execution context 的 `Runtime.addBinding({name:"__hrIsolatedSignal",executionContextName:"hr-isolated"})` 向主进程发 signal，主进程只在 `executionContextId` 属于主 frame 的 hr-isolated context 时接收。页面 main world **不存在** `window.__hrSignal`、`window.__hrDomPending`、`window.__hrDomEpoch` 或 `__hrOwn`；页面写同名 window 属性/调用伪造 binding 无效。`readScene` 用 CDP `Runtime.evaluate(contextId: hr-isolated)` 原子读取私有 `__hrReadScene()`（真实 `document.title`/`hasFocus`/visibility/viewport + `domPending`/`domEpoch`），不受 main-world `document.title` shadow/getter 或 synthetic focus 影响；synthetic focus 只能触发一个刷新，安全读数未变不会 scene/credit。`syncScene` 串行化；快照若 `domEpoch < lastDomEpoch`（await 期间已有更新 mutation 被消费）即丢弃并重读，不应用旧 title/credit。标题 scene 应用时若同批 `domPending` 或 `domEpoch > lastDomEpoch`，只对这一精确批次 `domEpoch(+1 if pending)` 记 `creditedDomEpoch`；下一个匹配 DOM epoch 的 mutation 只更新 `lastDomEpoch` 并 emit event 不递增 revision，不匹配/更旧/重复批次绝不吃 credit（旧 batch 忽略，新真实批次正常 `revision++`）。正式 act 的严格 `epoch`/`revision` 校验保持不变（仍返回 revision_mismatch）。导航/document/reload 的 `force`/documentChanged、focus/visibility signal 不延后；纯 style/text 变化仍由 debounce 后的 mutation 推进 revision。MutationObserver 与合并计时器在新文档 init 阶段先于页面脚本创建/捕获（保存原生 `setTimeout` 与 `__hrSignal` 引用），页面之后覆盖全局 `setTimeout` 或信号函数不能静默这个通道；`caps.events` 包含 `mutation`。

**capture**

- `roi`：`{x, y, width, height}`，视口 CSS 像素的整数；`null` 表示整个视口。越界返回 `roi_outside_viewport`；不是整数返回 `invalid_request`（`geometry` 在设备像素网格上描述这一帧）。
- `scale`：`css` 或 `device`；`format`：`jpeg` 或 `png`；`quality`：0–100（仅 jpeg）；`caret`：`initial` 或 `hide`。适配器对其它格式（包括 `raw`）继续拒绝 `unsupported_format`，caps 仍只声明 jpeg/png。
- 浏览器实现：`page.screenshot({type, clip, scale, quality, caret})`。`frame.w/h` 是图像的实际像素尺寸。`raw` 不是浏览器 CDP 截图格式；P07 change watcher 因此在 `browser-host` 构建请求 JPEG quality 100，由宿主 `zune-jpeg` 有界解码为 RGBA8（`store_watcher_frame`；`docs/CHANGE.md`），而不是要求 adapter 输出原始像素。JPEG 是有损显示像素，量化在 q100 下较小但不是 bit-exact raw。
- 截图前后各读一次场景，跨越场景变化的截图作废，返回 `scene_changed`（可安全重试）。
- 对齐：浏览器截的是设备像素。Chrome 把裁剪框起点按最近取整（.5 向上）对齐到设备像素，Playwright 先把裁剪框宽高向下取整为整数 CSS 像素。适配器据此把起点放在目标设备像素内侧四分之一设备像素处、宽高保持整数 CSS 像素再截图（`k = 1` 时裁剪框就是请求的 `roi`），并在远端够不到 ROI 最后一个 CSS 像素时把宽高加 1 CSS 像素。越界判断仍在对齐前用请求的 `roi` 做。
- `geometry`：`{roi{x,y,width,height}, origin_dev{x,y}, scale, dpr, width, height, viewport{w,h}}`，描述这一帧实际是什么：请求的矩形、图像左上角对应的视口设备像素、缩放方式、采集时的设备像素比、图像像素尺寸（取图像头里的实际尺寸，与 `frame.w/h` 相同）、视口的 CSS 尺寸。
- Rust 侧把 `geometry` 解码成 `Option<ImageGeometry>`：缺失或为 `null` 时是 `None`，宿主没有可用的几何；与 `frame.w/h` 不一致或字段不可用时整个响应是 `error{code: protocol}`。`ImageGeometry::to_viewport` / `from_viewport` 做两个方向的换算，见 `docs/COORDINATES.md`。

**candidates**

- 筛选逻辑与 `run.mjs` 的 `observe` 相同：排除 `a`、`iframe`、`form[action]`、`[disabled]` 内的元素和文本为 `reset` 的元素；宽高不小于 8 px；中心点落在 `roi` 内；按钮、文本框、文本域、`role=button`、`role=checkbox`，或指针样式且父元素不是指针样式；`elementFromPoint` 命中自身；可见。按 DOM 顺序最多 128 个。
- `x, y, w, h` 是**视口 CSS 像素的绝对坐标**，不是相对 `roi` 的偏移。
- `object_id` 在同一文档内稳定（同一元素多次列举得到同一个 id）。导航到新文档后 id 重新分配。
- `generation`：列举时的场景 epoch。
- 响应的场景元数据与 `items` 属于同一次列举：`epoch`、`revision` 在列举开始时采样，`captured_ns` 同为其适配器时钟时刻（宿主换算为单调微秒），`viewport` 为当时视口，`roi` 为实际列出的 CSS 矩形（请求 `roi:null` 时是整视口）。列举前后各读一次场景；若 epoch 或 revision 在列举期间变化，回复错误 `scene_changed`，不返回混合快照。
- 候选框必须**整个**落在列出的 ROI 内（中心在内不够）；`items` 最多 128 个。`epoch/revision/captured_ns/viewport` 在线上是可选的、全有或全无的一组：旧适配器只发 `items` 仍可解码，但宿主的生产候选来源不会发布缺少元数据的回包（fail-closed）。

**act**

| op | 目标 | 其它字段 | 语义 |
|---|---|---|---|
| `click` | `at` 或 `object_id` 的中心 | `button`、`hold_ms`、`count` | 移动到目标点，按下，`hold_ms` 后松开，重复 `count` 次 |
| `dblclick` | 同上 | `button`、`hold_ms` | 两次按下松开，第二次 `clickCount=2` |
| `fill` | `object_id` 或 `at`（该点最上层命中的文本框或文本域） | `text` | Playwright `fill`；对象形式与坐标形式都把目标绑定到真实 DOM 元素句柄 |
| `press` | 无 | `text`（键名）、`hold_ms` | 按下，保持，松开 |
| `key_down` | 无 | `text`（键名） | 按下并保持 |
| `key_up` | 无 | `text`（键名） | 松开；键没有按住时 `rejected`（`not_pressed`） |
| `hold_key` | 无 | `text`（键名） | 按下并保持，直到 `key_up`、`release` 或 `estop` |
| `hold_button` | 无（指针在当前位置） | `text`（`left`/`right`/`middle`） | 按下并保持，直到 `release` 或 `estop` |
| `move` | `at` 或 `object_id` 的中心 | `restore` | 移动指针；`restore` 为真时效果结束后移回原位置 |
| `drag` | `object_id` 的中心或 `from`（起点）、`at`（终点） | `button`、`hold_ms` | 指针移到起点，按下，按距离分步移到终点（每 16 CSS 像素一步，1–24 步），`hold_ms` 后松开 |
| `scroll` | `at` 或 `object_id` 的中心 | `text`（`"dx,dy"`，CSS 像素） | 在目标点滚轮 |
| `hover` | `object_id` | 无 | 指针移到对象中心 |
| `focus` | 无 | `window`、`restore` | `page.bringToFront()`；`window` 记在 `detail`；`restore` 为真时把焦点还给之前的页面 |
| `virtual_click` | `at` 或 `object_id` 的中心 | `window` | `document.elementFromPoint(x, y).click()`，不移动真实指针；`window` 记在 `detail` |

- `epoch` 必填。`revision` 可选（旧客户端可省略）；正式宿主总是填写其计划依据的场景 revision，适配器在开始与目标解析后的两个校验点上都要求 `msg.revision === scene.revision`，否则 `rejected`（`revision_mismatch`）。`ttl_ms` 可选：请求在适配器里排队等待的时间超过它就 `rejected`（`expired`）。`window` 可选（u64）。`restore` 可选，默认 `false`。
- `at` 是**视口 CSS 像素**，原点在视口左上角；越出视口返回 `rejected`（`out_of_viewport`）。裁剪采集的图像时，宿主先把图像像素换算成视口 CSS 像素再填 `at`。
- `from` 是 `drag` 的起点坐标，可选，与 `at` 同一坐标空间（视口 CSS 像素）。只有 `drag` 读它；其它 op 一律忽略（类型不对也不拒绝）。
- `op = drag` 时：`object_id` 与 `from` 至少给一个作为起点，`at` 是终点，必需。两者都给时以 `object_id` 为准：起点是元素当前中心，`from` 的值不采用（不查视口、不与终点比较），回执 `detail` 记 `from ignored: object_id is the origin`。`from: null` 与缺省相同。
- `drag` 的步数 = clamp(ceil(距离 / 16), 1, 24)，距离是起点到终点的视口 CSS 像素欧氏距离；中间各步等分，最后一步落在终点上。
- `from` 给出且不是 `null` 时类型必须合法：不是对象、缺 `x` 或 `y`、`x` 或 `y` 不是有限数，都回 `rejected`（`invalid_request`），`object_id` 在场时也一样。`null` 等同缺省，不算类型错误。
- `drag` 的请求校验都在第一个设备步骤之前，被拒绝时不触碰设备：

  | 情形 | 回执 |
  |---|---|
  | 缺起点（既无 `object_id` 也无 `from`） | `rejected`（`invalid_request`） |
  | 缺终点（无 `at`） | `rejected`（`invalid_request`） |
  | 起点等于终点 | `rejected`（`invalid_request`） |
  | 起点越出视口（`from`，或对象起点的中心） | `rejected`（`out_of_viewport`） |
  | 终点越出视口（`at`） | `rejected`（`out_of_viewport`） |

  校验顺序：起点先于终点。起点越界且同时缺终点时返回 `out_of_viewport`。
  行为变化：起点等于终点在旧实现里会执行一次零长度拖动，现在拒绝。
- `epoch` 的校验窗口：act 开始时读一次场景并比较 epoch（若带 revision 也比 revision）；解析目标（清空文本框时还会临时监听目标元素）之后再读一次、再比较一次；第一个设备步骤之后不再复查（`drag` 除外，见下文）。最后一次读场景到第一个设备步骤之间场景仍可能变化；动作执行期间场景变化时，动作按自己的结果回执，场景事件另行送达。
- 以上两次读场景各最多等待 2.5 秒，包含等候前一次场景读取的时间。急停会中断等待并回 `rejected`（`estop`），读取失败或超时回 `rejected`（`internal`）。此时动作尚未接触设备，迟到的读取结果不会重启动作。
- `drag` 的中途校验：按下按钮之后，适配器在每个移动步之前和松开之前重读场景。代次变了就立即松开按钮、不再执行后续步骤，回 `uncertain`（`epoch_mismatch`），`detail` 写明已完成几步（共几步）、终点是否到达、按键是否已释放。读取期间急停会中断等待并回 `uncertain`（`estop`）。读取失败或 2.5 秒内未能确认场景时也会尝试松开按钮，回 `uncertain`（`internal`）。迟到的读取结果不会继续拖动。
- `rejected` 的 act 不触碰设备：指针不移动，不产生按键或按钮事件。
- 回执三态：`rejected` = 确定没有触碰设备；`applied` = 动作已按请求完成；`uncertain` = 可能已产生效果，宿主不得重放。`drag` 中途停止是 `uncertain` 的一个例子（见第 7 节）。
- 同时给出 `object_id` 和 `at` 时，`at` 必须落在该对象上（`elementFromPoint` 命中），否则 `occluded`（`drag` 除外，它的 `at` 是终点）。
 - 坐标 `fill`（只给 `at`、不给 `object_id`）：`at` 是视口 CSS 像素点。适配器在解析目标时取 `document.elementFromPoint(x, y)` 的最上层命中元素作为真实 DOM 句柄，并按对象目标同样的条件校验：仍在文档上、可见（`checkVisibility`，含 opacity）、命中栈最上层就是它、未处于 `a`/`iframe`/`form[action]`/`[disabled]` 内且不是 `:disabled`、文本不是 `reset`、是 `input[type=text]`、无 `type` 的 `input` 或 `textarea`。它不使用 `undefined` 元素，不按坐标回放，也不向页面注入业务状态；该句柄只属于本动作，无在途动作后释放。拒绝发生在任何输入之前：`at` 缺失或类型不对为 `invalid_request`；点越出视口为 `out_of_viewport`；`elementFromPoint` 根本不返回的 `display:none`/`visibility:hidden` 等控件（命中落在别的元素或没有元素）按未命中处理：该点没有命中元素，或最上层不是可填写控件且其下也没有文本控件为 `not_fillable`；最上层不是可填写控件但命中栈下方有文本控件为 `occluded`；命中链接/框架/可提交表单/禁用元素（含 `:disabled`）或文本为 `reset` 为 `blocked_target`；命中元素后 `checkVisibility` 失败（如 `opacity: 0`）为 `target_hidden`；探测时元素已脱离文档为 `target_detached`。
 - `fill` 清空文本框时，Playwright 会全选并发送 `Delete`。仅当清空成功且隔离脚本与目标元素在同一文档中记录到同一次无修饰按键时，适配器才过滤这次 `user_input`。安装监听和读取结果各最多等待 100 ms。超时、急停、清空失败或检测到重叠按键时保留输入，清空结束后不再过滤。浏览器没有提供按键来源，用户恰在同一全选框内按下唯一一次相同的 `Delete` 时仍无法区分。对象形式与坐标形式走同一条清空路径：监听装在解析并命中后的那个元素句柄上，过滤后的 `Delete` 不产生 `user_input`；适配器本身不为它推进场景 revision（页面脚本因该按键自行改动 DOM 时仍按正常的 DOM mutation 计）。
- 目标在执行前重新校验：已脱离页面、不可见、被遮挡、位于 `a`/`iframe`/`form[action]`/`[disabled]` 内或文本为 `reset`，都拒绝。
- `fill` 的只读与 ARIA 禁用预检：目标必须是可填写的文本控件（`input[type=text]`、无 `type` 的 `input` 或 `textarea`；否则仍是 `not_fillable`）。在同一次目标 `evaluate`（对象形式）或坐标 `evaluate`（`fillTargetAt`）里读取原生 `readOnly === true` 与生效的 `aria-disabled`，两者都只作用于 `fill`。原生只读仅指 `readOnly === true`（等价 `[readonly]`），不扩展到 `aria-readonly` 或 `contenteditable`。`aria-disabled` 按 Chrome（Chrome AX）的生效规则从目标自身沿 `parentElement` 向上判定：跳过没有该属性或属性值为空串（含只有裸属性无值）的元素（Chrome 把空值当作未声明，继续继承）；遇到第一个非空值就停止，该原始值只转小写、不做首尾空白裁剪——恰好等于 `false`（含 `FALSE` 等大小写变体）则视为启用并可覆盖更高的 `true`，其它任何值都视为生效禁用，包括 `true`、`TRUE`、` True `、` TRUE `、带空格的 ` FALSE `、`maybe`、`0` 与纯空白；一路都没有声明时不禁用。生效为只读或禁用的目标为 `rejected`（`blocked_target`，`detail` 分别为 `fill target is readonly` / `fill target is aria-disabled`），对象与坐标形式、非空输入与 `text: ""` 清空使用同一判定，都发生在任何输入或设备步骤之前；通过预检的目标照常经过 Playwright 的完整 actionability 检查再 `fill`，不跳过任何检查，禁用目标也不会等到 Playwright 的 `fill` 超时。该规则只属于 `fill`：`click`、`drag`、`press` 等其它 op 的 `blocked` 条件不含只读或 `aria-disabled`，只读与 `aria-disabled` 禁用的控件仍可按原规则被点击。
- 不使用目标的 op（`press`、`key_down`、`key_up`、`hold_key`、`hold_button`、`focus`）忽略 `at` 与 `object_id`。
- `act` 按到达顺序串行执行；`release` **不排队等在途 act 后面**（尤其不等待 `press`/`click`/`drag` 的 `hold_ms` 睡眠），而在单独的释放顺序中立即执行：在途动作已经按住的键或按钮会在 `hold_ms` 尚未结束时抬起，原 act 之后的无跟随步骤不再重复抬起。只读请求各自独立处理，互不阻塞。
- `focus` 的 `restore` 是尽力而为：适配器只记得自己上次带到前台的页面；只有一个页面时无操作，并在 `detail` 里记 `restore: no other page`。
- `move` 的 `restore` 依赖适配器记录的指针位置。首次移动、主帧导航（含同 URL 重载与页内导航）、视口尺寸、DPR 或坐标映射变化后，原位置未知，`detail` 记 `restore: no known pointer position`。主移动已完成、回移前位置失效或视口在 2.5 秒内无法确认时，返回 `applied` 并在 `detail` 说明跳过回移。

**release**

- `keys`、`buttons` 是数组；缺省或 `null` 表示"该类全部按住的项"。
- `released` 只列**实际松开**的项，格式 `key:<键名>` 或 `button:<按钮>`。没有按住的不列。
- 释放 `hold_key`、`hold_button`、`key_down` 以及在途 `press`/`click`/`drag` 按住的键与按钮。
- 只有浏览器确认 `keyboard.up` / `mouse.up` 成功后才把对应项从 held 集合移除并写进 `released`；抬起失败的项留在 held 集合里，回执为 error，后续的 `release` 仍会重试。进程退出（`bye` 或输入结束）在关闭浏览器之前释放全部按住的输入。
- Rust 桥为每个由宿主发起的 `release`（单轮清理的 `release_for` 或紧停的全体释放）保留 ticket。成功回执（`ResponseBody::Release(released)`）发一条 `input.released` 观测量，**同时原样携带 `requested`（keys/buttons/all）和适配器返回的 `released` 列表**；桥不把 `released` 当成 "requested 的完整子集" 的证明，也不据此伪造已抬起项——没有列出的键/按钮仍留在适配器 held 集合里，调用方/观测量以 `released` 为准。`error` 回执或释放尚未回执时流关闭，则发 `input.release_failed`；对于非 all 的失败回执，桥把请求过的键/按钮重新放回该轮的 held 记录以便再次释放（流已关闭时设备不再可用，只记录失败，不重试）。成功的显式 `key_up`/`button_up` act 同样遵循“设备 applied 才从 held 移除”。`release_for` 先抽出该轮尚未开始的 act（包括它在重开的流上的 act）再发释放请求。

**eval**

- 受限 DOM 查询，不是任意脚本。`expr` 是 CSS 选择器，`args` 是要从每个匹配元素读取的属性名，白名单：`tagName`、`id`、`className`、`innerText`、`textContent`、`value`、`checked`、`disabled`、`hidden`、`href`、`src`、`type`、`name`、`placeholder`、`role`、`ariaLabel`、`title`、`visible`、`rect`。
- `value` 是数组，每个匹配一个对象（只含请求的属性），最多 64 个；文本截到 2000 字符。

**hello**

- `caps`：`{device, version, protocol, engine{channel, product, version}, ops[], formats[], scales[], events[], eval_props[], limits{candidates, eval_matches}}`。Rust 侧保留整个 `caps` 对象。
- `engine` 报告实际启动的浏览器引擎：`channel` 是请求的启动通道（默认 `chrome`）；`product` 与 `version` 取自启动后的浏览器（CDP `Browser.getVersion` 与 `browser.version()`，例如 `Chrome/155.0.8059.40` 或 `Edg/159.0.4402.78`）。探测失败时无法取得的字段为空串。旧适配器没有该字段；它只是报告，不参与执行授权（握手仍按 `ops` 等既有字段判定）。

## 4 错误码

非 `act` 请求失败时响应带 `error: {code, message}`。`act` 的回执总是带 `status`；`rejected` 与 `uncertain` 时带 `code`（没有则省略）和 `detail`。

| code | 含义 | 出现位置 |
|---|---|---|
| `invalid_request` | 字段缺失或类型不对 | 两者 |
| `roi_outside_viewport` | 矩形越出视口或为空 | 两者 |
| `out_of_viewport` | 目标点越出视口（`at`、`drag` 的 `from`、对象起点的中心） | act |
| `unsupported_format` | 不支持的图像格式 | 两者 |
| `capture_failed` | 截图失败或图像尺寸读不出 | 两者 |
| `scene_changed` | 截图期间场景变化 | 两者 |
| `unknown_type` | 未知的请求类型 | 两者 |
| `unsupported_protocol` | `hello.protocol` 不匹配 | 两者 |
| `epoch_mismatch` | `act.epoch` 不是当前场景代际（含同 URL 重载的新文档）；`drag` 中途变化时回 `uncertain` | act |
| `revision_mismatch` | `act.revision` 与当前场景 revision 不一致（DOM 变更或过期计划） | act |
| `expired` | 排队等待超过 `ttl_ms` | act |
| `unsupported_op` | 未知的 `op` | act |
| `unknown_object` | `object_id` 不在当前列表里 | act |
| `target_detached` | 目标已离开页面 | act |
| `target_hidden` | 目标不可见 | act |
| `blocked_target` | 目标在链接、框架、可提交表单或禁用元素（含 `:disabled`）内，或文本为 `reset`；`fill` 的可填文本控件原生 `readOnly`，或按 Chrome 规则生效的 `aria-disabled` 禁用（从自身向上第一个非空声明只转小写、不裁剪空白，仅精确 `false` 启用，其它值禁用；空串/裸属性视为未声明继续继承）（仅此 `fill` 预检，其它动作不因只读或 `aria-disabled` 被此码拒绝） | act |
| `occluded` | 目标点被别的元素盖住；坐标 `fill` 时命中栈最上层不是可填写控件但下方有文本控件 | act |
| `not_fillable` | `fill` 的目标不是文本框；坐标 `fill` 时该点没有可填写的文本控件 | act |
| `not_pressed` | `key_up` 的键没有按住 | act |
| `estop` | 紧停：未开始的拒绝，在途的中断 | act |
| `cancelled` | 开始之前被取消 | act |
| `internal` | 适配器内部错误 | 两者 |
| `protocol` | 回执无法解析（Rust 侧生成） | 两者 |
| `device_closed` | 设备已关闭或断流（Rust 侧生成） | 两者 |
| `overloaded` | 在途请求超过上限（Rust 侧生成，默认 1024） | 两者 |

## 5 时钟换算

- 两端读同一个 Windows 单调时钟：Rust `Instant`，Node `process.hrtime.bigint()`，起点不同。
- Rust 发两次 `hello`，适配器每次都在回执里带上自己的读数。第一次取 `caps`；第二次在适配器已经运行之后求偏移：偏移 = 适配器读数 − **回执到达时刻**的本地读数（适配器是在回执时取样，所以回执到达是离它最近的本地时刻）。
- 误差方向固定：映射结果相对真实时刻**只可能偏晚**，幅度是回执在管道上的传输加读线程唤醒时间，上界是这次交换的往返时间 `ClockSync::round_trip_ns()`。第一次交换的往返被适配器启动耗时主导（几百毫秒到几秒），只在适配器不回答第二次 `hello` 时才被采用。机器繁忙时读线程的唤醒可达数十毫秒，所以宿主要用这个上界判断时间戳的精度，不要假设它小于某个常数。
- 偏移是常数：两端读同一个单调时钟，映射保持先后顺序与时长（微秒取整的误差不超过 1 µs）。宿主自带的读数比适配器自己的纪元早多少，映射结果就整体早多少（通常不到 1 µs）。
- 适配器启动时刻对应宿主微秒 `now_us`（`StdioAdapter::spawn` 的参数）。之后适配器的 `started_ns` / `finished_ns` 换算成宿主微秒：`host_us = now_us + (adapter_ns − offset) / 1000`。早于锚点的读数夹到锚点；换算是单调的，所以 `finished` 不小于 `started`。
- `capture`：`started_ns` 是调用截图之前，`finished_ns` 是拿到图像字节之时。
- `act`：`started_ns` 是第一个设备步骤之前，`finished_ns` 是回执写出之时。被拒绝的 act 两者相等，都是判定时刻。
- `drag` 的两个读数覆盖整个拖动：从指针移向起点之前到按钮松开之后；中途停止的回执同样覆盖到按钮松开。
- Rust 侧的 `Response.sent_us` 是 `Device::send` 时宿主传入的 `now_us`，可用来算排队等待：`started_us − sent_us`。

## 6 estop 与 cancel

**estop（Rust → 适配器）**

- 单向，没有 `id`，不等回复。走紧急队列，排在所有还没写进管道的普通请求之前。
- 适配器收到后立即：锁存；所有未开始的 act 回 `rejected`（`estop`）；释放全部按住的键与按钮（包括 `hold_key`、`hold_button` 和在途动作按住的），并记一条 `log`；在途的 act 在下一个步骤边界中断，回 `uncertain`（`estop`）。
- 锁存到适配器进程退出为止：之后的 act 一律 `rejected`（`estop`），`release` 与只读请求（`scene`、`capture`、`candidates`、`eval`）照常。
- 没有复位语义。宿主要恢复操作就重启适配器进程。
- 松开一个按住的鼠标按钮时，如果指针下有元素，浏览器会完成一次点击（按下加松开）。`release` 与 `estop` 都是如此，这是浏览器的语义，适配器无法阻止；被 `rejected` 的 act 本身不产生任何按下。

**estop（适配器 → Rust）**

- 适配器自己发现无法继续驱动（页面崩溃、页面被关闭、浏览器断开、启动失败）时发 `estop{reason}`，然后退出。
- Rust 的 `poll()` 把 `event` 与 `estop` 放在同一批里普通响应之前。

**cancel**

- 只取消**尚未开始**的 act。适配器收到 `cancel{ids}` 立即处理：还在排队的 act 回 `rejected`（`cancelled`），响应 `{cancelled}` 列出真正取消的 id。已在执行的不受影响。
- Rust 侧分两段：还没写进管道的请求就地撤单（`rejected`，`cancelled`），不会在 cancel 之后才到达设备；已经写出的 act 把 id 转发给适配器，由适配器判断是否已开始。

## 7 不确定状态的处理

`act` 的回执有三态：`applied`（动作已按请求完成）、`rejected`（确定没有触碰设备）、`uncertain`（可能已产生效果，结果未知）。内核不得自动重放 `uncertain` 的动作。

| 情形 | 回执 |
|---|---|
| 断流或进程退出，请求还没写进管道 | `rejected`（`device_closed`） |
| 断流或进程退出，请求已写出但没有回执 | `uncertain`（`device_closed`） |
| 写管道失败（行没写完整，设备不会执行） | `rejected`（`device_closed`） |
| 回执无法解析、未知响应类型带 `id` | act 为 `uncertain`（`protocol`），其它请求为 `error`（`protocol`） |
| `act` 的响应带 `error` 信封而不是回执 | `uncertain`（信封里的 code） |
| 适配器在第一个设备步骤之后出错 | `uncertain`（`internal`） |
| 适配器在第一个设备步骤之前出错 | `rejected`（`internal`） |
| estop 中断了已开始的 act | `uncertain`（`estop`） |
| `drag` 中途场景代次变化：按钮已松开，后续步骤未执行 | `uncertain`（`epoch_mismatch`） |

- 每个请求恰好结算一次。断流时所有在途请求先结算，然后发 `Closed` 作为会话的最后一条消息；之后 `send` 立即返回 `rejected`（`device_closed`），`cancel`、`estop` 是空操作。
- 顺序是确定的：断流时在途请求按 ticket 顺序结算，然后 `Closed`；关闭之后 `send` 的请求立即被拒，回执排在 `Closed` 之后，按 `send` 的先后排列。
- 适配器从不重放任何请求。

## 8 Rust 侧接口

```rust
pub trait Device: Send + Sync {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket;
    fn poll(&self) -> Vec<DeviceMessage>;
    fn cancel(&self, tickets: &[Ticket]);
    fn estop(&self, reason: &str);
    fn caps(&self) -> Caps;
}
```

- 所有方法立即返回，不阻塞在设备上。`StdioAdapter` 内部有一个读线程、一个写线程和一个回收线程，共享一把锁；`send`、`poll`、`cancel`、`estop` 只动内存里的队列。
- `poll()` 的顺序：先 `event` 与 `estop`，再响应与日志，各自保持到达顺序。
- `StdioAdapter::spawn(program, args, now_us)` 完成 `hello` 后返回；`shutdown()` 发 `bye`、关闭 stdin 并等设备进程退出。丢弃适配器时非阻塞地关闭，回收线程最多等 `shutdown_timeout`（默认 5 秒）后杀掉进程。
- 适配器的 stderr 按字节逐行读入，转成 `Log`（来源 `Adapter`）：非法 UTF-8 用替换字符表示，不会让转发线程退出；单行超过 16 KiB 的部分截掉，并在日志末尾标注，`stderr_truncated()` 给出被截断的行数。同步写 stderr 的设备不会因为管道无人读而卡住。协议异常（坏行、未知类型、陌生 id）记为来源 `Transport` 的 `Log`。
- 单行上限 64 MiB，超出的行丢弃并记日志。
- 启动失败时 `spawn` 返回 `SpawnError::Closed`，其中带退出码、设备自己发的 `estop` 原因和最近 5 行 stderr。返回之前设备进程已被杀掉，本次启动创建的线程都已结束。

浏览器适配器的退出顺序：释放按住的输入，关闭上下文，请求浏览器关闭（最多等 1 秒）。Chrome 不一定响应 `Browser.close`；此时先杀掉浏览器进程，再杀掉它已知的子进程，然后才退出。

Windows 上，每个 `StdioAdapter` 在设备开始运行前，把本次启动的进程放入独立的 Job。
这样，设备在 `hello` 前创建的辅助进程也随设备一起退出。正常关闭先发送 `bye`，
设备退出后清理剩余辅助进程。回收线程同时等待设备退出和宿主关闭信号。设备自行退出时，
即使辅助进程还持有输出管道，读取线程也能在清理之后读完剩余回执并报告断流。
启动失败时，宿主在等待管道线程退出前完成清理。
若系统拒绝创建或分配 Job，本次启动直接报错。其他同名设备会话
不受影响。该机制只管理受信设备的生命周期，不能用于装载不受信的程序。

## 9 与旧 bridge.mjs 的差异

| 维度 | 旧 `bridge.mjs` + `run.mjs` | 新适配器 |
|---|---|---|
| 管道 | 一条全局 `exclusive` 锁，请求、回复、效果到设备 ACK 全程串行 | 每请求独立处理；只有设备动作串行；读请求不被在途动作阻塞 |
| 紧停 | 没有独立通道，别的控制 RPC 被效果阻塞 | `estop` 走紧急队列，适配器收到即处理并释放按键 |
| 取消 | 无 | `cancel` 取消未开始的 act |
| 断流 | `run.mjs` 断流即停止整次试验 | 每个在途请求按"是否可能已发出"结算为 `rejected` 或 `uncertain`，不重放 |
| 场景校验 | `check` 比较 URL、可见、焦点、标题和正文首行 | `epoch`（URL、标题、焦点、可见性、视口以及同 URL 主帧重载/导航的新文档）与 `revision`（含 DOM 变更）；正式宿主 act 携带 epoch 与 revision，二者变化即拒绝 |
| 时效 | JS 用 `observedAt` 和 `ttl` 自行判断 | 内核判定；适配器另按排队等待时间校验 `ttl_ms` |
| 目标校验 | 命中测试、裁剪区、`reset`、可见性 | 同等检查，另加"链接、框架、可提交表单、禁用元素内"的拦截 |
| 截图 | `check` 前后各一次，场景变化抛错 | 同样前后各读一次场景，变化返回 `scene_changed` |
| 候选控件 | 坐标相对裁剪区 | 视口绝对坐标 |
| 主动事件 | 由 `run.mjs` 轮询（200 ms） | 适配器主动推送 `scene`、`navigation`、`dialog`、`console`、`user_input` |
| 对话框 | 由 `demo.mjs` 处理 | 适配器一律 `dismiss`，并发 `event{kind:"dialog"}` |
| `eval` | 无（任意 `page.evaluate` 散落在各处） | 受限 DOM 查询：选择器加属性白名单 |
| 进程关系 | Node 宿主 spawn 内核 exe，JS 驱动页面 | 内核 spawn 适配器，适配器驱动页面 |

## 10 测试

- Rust：`kernel/tests/adapter.rs`，设备是假适配器 `kernel/tests/fixtures/adapter-echo.mjs`（可暂停读取、停止读取后退出、发出任意行）。覆盖：请求响应关联（含乱序）、主动事件与优先通道、estop 越过排队请求并拒绝未开始的 act、cancel、断流结算且不重放、时钟换算、协议噪声、超限、hello 失败、`drag` 的起点 `from` 过线后被设备原样读出（坐标起点、对象起点、两者都给、不带 `from` 的旧请求）。`from` 的线格式另由 `kernel/src/adapter/protocol.rs` 的单元测试覆盖（带坐标、缺省为 `null`、与 `object_id` 并存）。
- Rust：`kernel/tests/adapter_geometry.rs`，坐标契约：DPR 1 / 1.5 / 2 × `css` / `device` × 整屏 / ROI 偏移 / 奇数原点与奇数尺寸的换算、最后一列与最后一行、视口边界夹紧、图像外拒绝、`from_viewport` 不是单值逆；`capture` 响应里的 `geometry` 经一个用 `node -e` 启动的假适配器过线解码，以及不可用的几何被拒。
- Node：`browser/adapter.test.mjs`（`node --test`），headless Chrome（设 `HRT_TEST_CHANNEL=msedge` 时同一页面与用例改跑已安装的 Microsoft Edge）加本地 `browser/adapter-fixture.html`（file://）。覆盖：每种 `act.op`、`scene`、`capture`、`candidates`、`release`、`eval`、epoch 校验窗口的两侧、`rejected` 无副作用、ttl 过期、cancel（含三行同块）、estop、主动事件、并发不阻塞、启动失败、进程退出。不访问外网。
 - Node：同一文件里的坐标 `fill` 用例：固定非原点坐标 `(815, 240)` / `(815, 305)` 命中文本输入与 textarea 并返回 `applied`，对象形式 fill 同时保持原行为；非可填写按钮、禁用输入、链接内输入、`opacity: 0` 输入、被覆盖层遮挡的输入和越界点分别以 `not_fillable` / `blocked_target` / `target_hidden` / `occluded` / `out_of_viewport` 拒绝且无值变化、无按键、无指针移动；空文本坐标清除后值为空、无 `user_input` 事件且 revision 不变；过期 epoch/revision、排队超时和 estop（排队中与锁存后）都不产生输入。
- Node：同一文件里的只读 / `aria-disabled` `fill` 用例：对象与坐标两种形式对只读 input、只读 textarea、`aria-disabled="true"` 的 input、祖先 `aria-disabled="true"` 内无更近声明的 textarea 填字和空文本清除都 `rejected`（`blocked_target`，detail 分别为 `fill target is readonly` / `fill target is aria-disabled`），值不变、无 `user_input`、无按键、无指针或按钮事件；`TRUE`、祖先 `" True "`、祖先 `" TRUE "`、带空格的 `" FALSE "`、standalone `"maybe"`/`"0"`/纯空白、以及祖先 true 内空值 `aria-disabled=""` 的 input 同样 `rejected`+`blocked_target`；而祖先 `aria-disabled="true"` 内自身 `aria-disabled="false"` 的 input、经 `aria-disabled="FALSE"` 中间层再到无属性 input、以及 standalone `aria-disabled="FALSE"` 或空值（Chrome 视为未声明）的 input 在对象与坐标两种形式下都能填字并清空（值逐次变化）；`aria-disabled="false"` input 与普通 input/textarea 在两种形式下都能填（`aria-disabled="false"` input 也能以对象和坐标形式清空）；只读、`aria-disabled` 与 `aria-disabled="false"` 的 input 仍能被对象和坐标 `click` 命中（指针事件与计数可见），之后 `fill` 仍被拒绝。
- Node：同一文件里的拖动用例：坐标起点（`from` + `at`）与对象起点（`object_id` + `at`）都命中（指针事件与原生拖放的 `drop`）；两者都给时 `object_id` 为准并在 `detail` 里记明；步数按距离（10 / 16 / 17 / 40 / 1000 CSS 像素 → 1 / 1 / 2 / 3 / 24 步）；缺起点、缺终点、起点等于终点、起点或终点越界、`from` 类型非法（含 `object_id` 在场）都 `rejected` 且带正确 `code`、不触碰设备；对象起点的中心越出视口为 `out_of_viewport`；其它 op 忽略 `from`；拖动中途场景代次变化回 `uncertain`（`epoch_mismatch`）且按键已松开、后续步骤未执行；estop 中断拖动时按键已松开。
- Node：同一文件里的坐标用例，`--device-scale-factor` 1、1.5、2 各跑一遍：`scene` 的 dpr、图像尺寸与 `geometry` 字段、候选坐标是视口 CSS 像素、换算后的 `click` 命中控件、奇数 ROI（781,361 起 241×241）的图像尺寸与末像素换算，以及不换算时点不中。
- 测试自己负责收尾：每个适配器进程都通过 `bye` 或关闭 stdin 结束；全部用例结束后等待本次启动的 Chrome 进程从系统进程表里消失（Windows 上最多等 60 秒）。
