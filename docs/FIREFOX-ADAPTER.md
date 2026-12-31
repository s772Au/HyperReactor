# Firefox 第二引擎适配器（受控来源）

本文说明 `browser/firefox-adapter.mjs`：同一 `hyperreactor-adapter/1` 协议（见 [ADAPTER-PROTOCOL.md](ADAPTER-PROTOCOL.md)）的第二个浏览器引擎实现，基于 `playwright-core` 的 Playwright Firefox（本机实测 Firefox 162.0）。**它只服务于受控、显式 allowlist 的来源（仓库本地 fixture 页面是基线）；不是 `browser/adapter.mjs`（Chromium CDP 隔离世界）的安全等价替代，不得用于任意不可信网页。**

## 1 定位与不声称的事

- Playwright Firefox 没有公开 Chromium CDP `hr-isolated` isolated world 的等价 API。本适配器的场景读取、MutationObserver、焦点/可见性/输入信号、`candidates` 与 `eval` 都运行在页面**主世界**（main world）。受控页面脚本与适配器共享全局对象；页面 JS 可以读取辅助函数、伪造 `__hrSignal` 绑定信号，也可以通过重定义 DOM getter 影响 `__hrReadScene` 的读数。这不是安全边界。
- 因此它只适用于：操作者编写并信任其全部脚本、没有外部资源引用的本地 fixture / allowlist 页面（本仓库的 `browser/firefox-fixture.html` 是基线）。**不要对生产环境中的不可信网页、第三方站点或用户内容使用本适配器。**需要任意不可信网页的隔离保证时，请使用 Chromium 适配器的 CDP isolated world 路径。
- 适配器默认 fail-closed：没有显式 `--url` 不启动；`--allow-root` 之外的 `file://` 和 `--allow-origin` 之外的 `http(s)` 在启动前被拒绝（退出码 2，stdout 不输出协议）；运行中越界的处置、可检测时机与例外见第 3 节（并非所有通道都能预先阻止或报告）。
- 本适配器沿用 `package.json` 已有的 `playwright-core` devDependency，是可单独 spawn 的协议子进程。它提供显式的 `npm run test:firefox` 复验入口，仍未接入默认 `npm test`、Cargo 或 CI，使用时必须显式启用（见第 10/11 节）。Host 现在会把 `device.channel`、`device.allow_roots` 和 `device.allow_origins` 传给浏览器适配器。Windows `hr-host` 在启动前以 `capability_unavailable: firefox_host_job` 拒绝该适配器，直到真实 Job 集成通过独立验收。支持宿主传入的 `--channel firefox`，其它通道值会在启动前拒绝；没有 Chromium 式浏览器进程树强杀兜底。

## 2 运行

```sh
# 受控 fixture（默认 allow-root 就是适配器所在目录 browser/，可不写 --allow-root）
node browser/firefox-adapter.mjs --url file:///<worktree>/browser/firefox-fixture.html --headless --channel firefox

# 显式 allow-root；省略 --headless 则是有头模式（本交付未在 CI 实测有头）
node browser/firefox-adapter.mjs --url file:///<worktree>/browser/firefox-fixture.html \
  --allow-root <worktree>/browser --headless

# HTTP 只允许显式 allow-origin（精确 origin，不能带路径/凭据）
node browser/firefox-adapter.mjs --url http://127.0.0.1:8080/fixture.html \
  --allow-origin http://127.0.0.1:8080 --headless

# 真实 Firefox 测试（headless；不访问外网，只用 127.0.0.1 临时端口）
npm run test:firefox
```

测试硬依赖已安装的 Playwright Firefox（`npx playwright install firefox`，或复用已有的 Playwright 浏览器缓存 / `PLAYWRIGHT_BROWSERS_PATH`）。缺少浏览器时 `firefox.launch` 会在 `before` 钩子里报 `Executable doesn't exist …`，整轮测试**失败**而不是跳过（测试文件没有 skip/todo 守卫）。适配器自身没有 `--channel` 参数（严格解析会以退出码 2 拒绝未知参数），引擎固定为 Playwright Firefox。

启动参数：

| 参数 | 语义 |
|---|---|
| `--url <url>` | 必填且非空；必须是 `file://`（位于 allow-root 内）或 `http(s)://`（origin 在 allow-origin 内）。其它 scheme 或 allowlist 外 → stderr 说明 + 退出码 2，不启动浏览器。 |
| `--channel firefox` | 可选的宿主浏览器通道标识。Firefox 适配器只接受 `firefox`，其它值或空白值在启动前拒绝。省略时按 Firefox 适配器本身运行。这样 `hr-host` 可直接把 `device.channel` 传给第二引擎。 |
| `--allow-root <dir>` | 可重复；必须存在且是目录（realpath 后）。省略时只允许本适配器所在目录（仓库 `browser/`，即同仓库 fixture），不会回退到 `/` 或工作目录。显式给出时**替换**默认值，不叠加。 |
| `--allow-origin <origin>` | 可重复；必须是 `http://host[:port]` 或 `https://host[:port]` 形式的 origin（URL 解析后不得有用户名、密码、路径、查询或片段）。按 `URL.origin` 精确匹配（默认端口归一化）。 |
| `--headless` / `--headed` | 互斥；默认有头（与 Chromium 适配器一致），测试固定传 `--headless`。`--headed` 只是显式声明有头。 |
| `--user-data-dir <dir>` | 可选持久 profile（空白值拒绝）；省略时 Playwright 使用临时 profile，退出时清理。本交付未单独实测该分支。 |
| `--viewport <WxH>` | 默认 `1280x720`；只接受正整数 `WxH`。`native` 不支持（启动前退出码 2）。 |
| `--device-scale-factor <n>` | 正数，默认 1；作为 Playwright Firefox 上下文的 `deviceScaleFactor`。实测 1 / 1.5 / 2 生效（含非整数），输出场景的真实 DPR。 |

退出码：`0` = `bye`、stdin 关闭或 SIGINT/SIGTERM/SIGHUP 的正常关闭（先释放全部按住项、关闭上下文与浏览器）；`1` = 启动失败或运行期 estop（页面崩溃/关闭/浏览器断开/来源策略违例）；`2` = 参数或启动来源被拒绝（不启动浏览器、不输出协议）。

`hello.caps`（运行期实际值）：`device:"browser"`、`version:"1.0.0"`、`protocol:"hyperreactor-adapter/1"`、`engine:{channel:"firefox", product:"Firefox/162.0", version:"162.0"}`（`version` 取自启动后的 `browser.version()`，`product` 取自运行页面 `navigator.userAgent` 的 `Firefox/<v>` token；探测失败字段为空串）、`ops` 14 项（见第 5 节）、`formats:["jpeg","png"]`、`scales:["css","device"]`、`events:["scene","dialog","console","user_input","navigation","mutation"]`、`eval_props` 与 `limits:{candidates:128, eval_matches:64}` 与 Chromium 适配器相同。

## 3 受控来源白名单模型（fail-closed）

策略在**启动浏览器之前**构建并校验 `--url`（参数/来源被拒绝 → 退出码 2，不启动浏览器）。运行期的校验点是：`context.route` 可见的直接 `http(s)` 请求、所有帧的 `framenavigated`、带 `redirectedFrom()` 的 `page.on("request")` 重定向跳转、新窗口事件、WebSocket 事件和最终的 `page.url()`。**并非所有通道都能预先阻止或报告**：`file://` 子资源不可拦截也不报告；`file://` 越界导航与重定向跳转只能检测后立即 estop+关闭（重定向目标可能已被联系）；WebSocket 握手可能已到达对端。逐项状态见下表与第 10 节。

1. **`file://`**：`fileURLToPath`（拒绝非空/非 localhost 主机）→ 规范化路径：已存在的路径 `realpathSync.native` 解析符号链接/Windows 联接（junction）；不存在的路径沿最近的已存在父目录解析后再拼回。**只有 ENOENT/ENOTDIR 允许这样回退；其它 realpath 错误（EACCES/EPERM/非法参数等）一律 fail-closed（`canonicalPath` 返回空 → `file path could not be resolved safely (realpath failed)`，不启动浏览器）。** Windows 下大小写折叠后按路径段判断是否位于任一 allow-root 内（`path.relative` 不以 `..` 开头且非绝对路径，或相等）。`file://` 的查询/片段不参与路径判断。启动测试覆盖：allow-root 内指向根外目录的 junction/符号链接被拒（exit 2）；含 NUL 字节、`realpathSync` 报 `ERR_INVALID_ARG_VALUE` 的 `file://` URL 被拒（exit 2）。
2. **`http(s)://`**：URL 不含用户名/密码，且 `url.origin` 在 `--allow-origin` 集合内；其余一律拒绝。
3. **`about:blank` / `about:srcdoc`**：只作为框架的惰性内部文档允许；不能作为启动 `--url`。其它 scheme（`data:`、`blob:`、`javascript:`、`ws:` 等）拒绝。

运行期强制（“状态”说明哪些已纳入自动化用例、哪些仅代码路径或探针、哪些是文档化残留；自动化用例清单见第 9 节）：

| 事件 | 处置与状态 |
|---|---|
| 启动：`--url` 策略外 / 参数错误 / realpath 不可安全解析 | 已测：退出码 2，stderr 说明，stdout 为空（不发协议）。覆盖缺/空白 URL、allow-root 外 file（绝对路径/规范化后越界）、junction/符号链接逃逸、NUL 路径 realpath 错误、未 allow-origin 的 http、非法 allow-root/origin/viewport/headed+headless、默认根仅同仓库 fixture。 |
| `context.route("**/*")` 看到直接 `http(s)` 请求 | 已测（允许页可驱动；越界导航目标服务器 0 命中；越界子帧启动被中止且 0 命中；同源重定向跟随）：允许 → `continue`；越界的**导航请求**（主帧或子帧）→ 先发 `estop{reason:"source policy: blocked request outside the allowed sources: …"}` 并开始关闭，同时 `route.abort("blockedbyclient")` 阻止提交；越界的非导航子资源 → `route.abort` + `log(warn)`，适配器继续运行（该子资源分支未单独断言）。 |
| **导航重定向跳转**（`302` 目标） | 已测（raw 子进程，exit 1）：**Firefox 的 Playwright route 不会收到重定向后的请求**（实测：只有首个请求进入 route；重定向目标只触发 `request`/`response`/`framenavigated`）。适配器用 `page.on("request")` 检测带 `redirectedFrom()` 的新请求，越界即发 `estop` 并关闭；`framenavigated` 是最后一道防线。**该跳转可能已经到达服务器**（无法在 Firefox 路由层预先阻止；测试允许目标被联系 ≤1 次），这是文档化残留；适配器不会再驱动该页面。 |
| **`file://` 请求与导航** | 导航已测（提交后 `framenavigated` → estop + exit 1）；**子资源不可拦截也不报告（残留/未测）**：Playwright Firefox 的 `route` 不拦截 `file://`（实测 route 回调为空），`request` 事件也不报告 file 子资源。`file://` 主帧/子帧导航在提交后校验，越界 → 立即 `estop` + 关闭（不可能在提交前阻止，属于“立即终止”而非“阻止”）。越界 `file://` 子资源（图片/脚本等）可被允许根内的 file 页加载而不触发任何检查——受控 fixture 必须禁止引用 allow-root 之外的文件资源。 |
| 子帧 | `about:blank`/`srcdoc` 允许；子帧 `http(s)` 导航走 route（越界中止+estop，已测，目标 0 命中）、`file://`/其它导航在 `framenavigated` 校验并 estop（代码路径）；同源子帧已测可加载且主文档可驱动。 |
| 新窗口/弹窗（`context.on("page")`） | 不允许：`violation` → estop 并关闭该页（只支持一个受控页面）。**仅代码路径，未纳入自动化用例；新窗口在事件到达/关闭前可能已开始加载并联系目标。** |
| WebSocket（`page.on("websocket")`） | route 无法检查其内容：任何 WebSocket 尝试在事件触发时立即 `estop` + 关闭。**探针实测（Firefox 162.0，本地 upgrade 服务器）：`websocket` 事件 1 次、`request` 事件 0 次、服务器 upgrade 命中 1 次——握手/升级可能已在 estop 前到达对端；事件存在已验证，但未纳入 30 个自动化用例。** |
| 下载（`page.on("download")`，`acceptDownloads:false`） | 取消并 `log(warn)`，不 estop。**仅代码路径，未纳入自动化用例。** |
| 对话框 | 已测：一律 `dismiss`（`alert`），并发 `event{kind:"dialog"}`（不代页面确认）。 |
| 最终 `page.goto` 结束后的 `page.url()` | 再校验一次；若已不在 allowlist → `violation` + estop。**仅代码路径（启动/导航已有 route 与 framenavigated 覆盖，未单独构造触发用例）。** |
| `data:`/`blob:`/其它 scheme 的导航 | 若提交后触发 `framenavigated`，通用 `checkUrl` 拒绝并 `violation`（estop+关闭）。**仅代码路径，未测试。** |
| 页面崩溃 / 页面被关闭 / 浏览器断开（`emergency`） | 发 `estop{reason}` + `shutdown(1)`。**仅代码路径，未纳入自动化用例（没有崩溃/断开恢复测试）。** |
| 其它：file 页内 form POST、非导航请求的跨源重定向、Service Worker/WebRTC/Worker/DNS 预连接 | form POST 等未单独测试；非 route 通道不在模型内（受控 fixture 不使用的假设）。 |

**不设防或只能事后处置的部分（必须理解）**：主世界脚本可伪造场景/变更/输入信号，可在适配器做出判断前篡改 DOM 读数，可读取协议辅助函数；`file://` 子资源越界不可拦截也不报告（允许根内的 file 页可加载根外的 file 脚本/图片，代码执行不在 allow-root 边界内）；重定向跳转不能预先阻止（目标可能已被联系）；WebSocket 握手可能已到达对端才触发 estop；新窗口在关闭前可能已开始加载并联系目标；WebRTC/Service Worker/Worker/DNS 预连接等非路由通道未纳入模型（controlled fixture 不使用的假设）。这些正是“仅受控 allowlist 来源”的边界；弹窗/WebSocket/下载/崩溃/断开的处理主要靠代码路径与探针，未纳入 30 个自动化用例。

## 4 scene、epoch 与 revision

- `scene` 响应字段与 Chromium 相同：`url/title/foreground/visible/viewport{w,h,dpr}/epoch/revision`。`foreground` 取 `document.hasFocus()`，`visible` 要求 `document.visibilityState==="visible"` 且视口映射可用（`visualViewport` 为空/缩放/偏移时报告不可见并拒绝坐标与对象动作、hold_button、截图与候选查询）。
- 新文档：`context.addInitScript` 在页面脚本之前运行（仅顶层帧；`window.top` 守卫），通过 `context.exposeBinding("__hrSignal")` 发 `document` 信号。`framenavigated`（主帧）与 `document` 信号都会调用 `documentChanged()` → 下一次 `syncScene` 强制 `epoch++`/`revision++`，并发出新 `scene` 与 `navigation{url}` 事件。覆盖：同 URL reload（新文档 init）、不同 URL 新文档、同文档 history/hash 导航（`framenavigated`）。旧 epoch 的 act 在开始/目标解析后两次校验中必然 `epoch_mismatch`，被拒绝且不触碰设备（测试覆盖 reload/hash/新 URL 三种情形与设备未动断言）。
- URL、标题、焦点、可见性、视口尺寸/DPR 任一变化：`epoch++` + `revision++` + `event{kind:"scene"}`。DOM 变更：MutationObserver（50 ms 合并）→ `revision++`（不改变 epoch）+ `event{kind:"mutation"}`；标题与同一批变更的 credit 逻辑沿用 Chromium 的 `lastDomEpoch/creditedDomEpoch/domPending` 规则。
- 每次活动（`scene` / `capture` / `candidates` / `act` / `eval`）前用 `syncScene()` 串行读取并应用最新场景。读取失败/超时（2.5 s）→ `internal`；`capture` 前后 epoch 不同 → `scene_changed`；`candidates` 前后 epoch 或 revision 不同 → `scene_changed`。
- 输入暂存：`document` 信号后的过渡文档最多保留 64 条 `user_input`，从首条起最多 2.5 s；再次导航/新文档/读场景失败/超时丢弃。
- **主世界差异**：Chromium 的 `readScene`/observer/信号只在 CDP `hr-isolated` world 中运行，页面无法伪造；本适配器的这些机制是 `addInitScript` + `exposeBinding` 安装在主世界，`__hrReadScene`/`__hrSetOwn` 定义为不可写/不可配置属性以减少误覆盖，但受控页面仍可故意干扰。
- **未实测的运行期变化**：`scene` 代码会在读到视口尺寸/DPR/焦点/可见性变化时 `epoch++`，init 脚本监听了 `visualViewport`/`resize`/`scroll`/`focus`/`blur`/`visibilitychange`；但 headless Firefox 中 `window.blur()` 不改变 `document.hasFocus()`、`window.resizeTo()` 是空操作（实测），且协议没有 resize 消息，因此**运行中的焦点/可见性/视口/DPR 变化未在测试中触发**；已实测的是启动时不同 `--viewport`/`--device-scale-factor` 下的场景与映射（第 6 节）。有头模式下的用户拖拽窗口/切换焦点属于未测项。
- 初始 `about:blank` 文档的 init/信号被忽略（避免夹具页面加载前发出空白场景）；启动稳定后的 `scene` 是目标页面。

## 5 act、三态、release/cancel/estop

`caps.ops` 声明并实现了全部 14 项（与 Chromium 适配器同名同参）：`click、dblclick、fill、press、key_down、key_up、hold_key、hold_button、move、drag、scroll、hover、focus、virtual_click`。`caps.events` 声明 `scene、navigation、mutation、dialog、console、user_input` 均已实现并发出（`user_input` 的外部真实用户输入正路径在 headless 测试中无法注入，只验证了“适配器自身输入不被误报”；见第 10 节未测项）。

- 校验顺序与 Chromium 一致：`estop` 锁存 → `op` 支持 → `epoch` 必填 → `ttl_ms` 类型与排队过期（`expired`）→ 第一次场景校验（`epoch`/可选 `revision`）→ 视口映射 → 目标/参数解析（`invalid_request`/`unsupported_op`/`unknown_object`/`target_detached`/`target_hidden`/`blocked_target`/`occluded`/`not_fillable`/`not_pressed`/`out_of_viewport` 等）→ 第二次场景校验 → 首个设备步骤。**`rejected` 不触碰设备**（测试对指针 moves/downs/ups 与页面输出做未变断言）。
- `act.at/from` 为视口 CSS 像素，越出 `[0,w)×[0,h)` → `out_of_viewport`（`rejected`）。`drag` 的步数 = `clamp(ceil(欧氏距离/16),1,24)`，最后一步落在终点；起点/终点缺失、相等、类型非法、越界在首个设备步骤前拒绝；`object_id` 与 `from` 同给时以对象中心为起点并在 `detail` 记 `from ignored: object_id is the origin`。
- `drag` 每步与最终松开前重读场景（`syncScene` 后比较 epoch；焦点/可见性/导航都会改变 epoch）。任何中途停止都会在写回执前松开按钮：`uncertain`，`detail` 形如 `drag stopped (epoch_mismatch|estop|…) after N of M steps; the destination was [not] reached; the left button was [released|not released]`。`estop` 中断 `drag` 同样先释放再回 `uncertain(estop)`；测试验证了页面真实收到 `pointerup`（`buttons=0`）、已移动步数等于 `done`、回执后没有继续移动、`release {}` 为空。
- `release` 走独立串行链，不排队在途 act/`hold_ms` 后面：在途 `press`/`click`/`drag` 按住的键与按钮立即抬起；只有浏览器确认成功后才从 held 集合删除并列入 `released`（`key:<k>`/`button:<b>`）；失败留在 held 集合且回执为 `error{code:"internal"}`。缺省/`null` 数组表示该类全部；显式空数组不释放任何项。测试验证 1500 ms `press` 的 `keyup` 在 release 后立即到达页面且 release 响应远早于 hold 结束。
- `cancel{ids}` 只取消仍为 `queued` 的 act（回 `rejected(cancelled)` 并在 `cancelled` 列出）；正在执行、未知或重复 id 忽略。测试验证运行中的 700 ms hold 不受影响、排队中的 click 被取消、随后带 `ttl_ms:100` 的 click 在队列等待后 `expired`，二者均未触碰页面。
- `estop{reason}` 到达即处理（无 id）：同步锁存 `stopped`、拒绝所有排队 act（`rejected(estop)`）、中止 hold/sleep 与场景等待、释放全部 held 键/按钮（`log(warn,"estop (…): released …")`）；在途 act 在下一检查点回 `uncertain(estop)`。锁存到进程退出：之后所有 act 回 `rejected(estop)`，但 `scene`/`capture`/`candidates`/`eval`/`release`/`hello` 照常工作；无复位、不重放。测试验证 5000 ms `press`/4000 ms `drag` 被 estop 后 <2 s 回执、真实 `keyup`/`pointerup`、`release {}` 为空、后续 act 被拒且页面未动。
- `bye` / stdin 关闭 / 信号：写回执（若有）→ 释放全部 held → 关闭上下文与浏览器（等待最多 5 s 再退出）→ 退出码 0。
- 主世界差异：Chromium 的 `own` 计数在 isolated world；本适配器通过 `page.evaluate("__hrSetOwn")` 设主世界计数。`fill` 在 Firefox 清空非空输入框时会产生一次受信任 `keydown Delete`（实测），适配器为 `fill` 预留 1 个 own 计数消耗它，act 结束时把计数归零；没有 Chromium 的 clear-watch 逐事件核对。其副作用是 fill 执行期间恰逢外部用户按下的按键可能被当成 own 吞掉（受控 fixture 假设下可接受）。

## 6 capture、坐标与 DPR（实测 Firefox 裁剪规律）

请求/响应字段与错误码完全按 ADAPTER-PROTOCOL：`roi`（NULL 或整数 CSS 矩形）、`scale`（`css`/`device`）、`format`（`jpeg`/`png`，其它含 `raw` → `unsupported_format`）、`quality`（0–100 整数）、`caret`（`initial`/`hide`，Playwright 截图前注入样式，Firefox 实测接受）。`frame.w/h` 由返回的图像头（PNG IHDR / JPEG SOF）读取；`geometry = {roi, origin_dev, scale, dpr, width, height, viewport}`，与图像头一致。前后各读一次场景，**epoch** 变化 → `scene_changed`（DOM-only revision 变化不使截图作废，与 Chromium 相同）。

Firefox 截图由 Playwright Firefox 的裁剪实现决定。本机实测（Firefox 162.0 / playwright-core 1.66.0，Windows）：

- `scale:"css"` → 图像尺寸 = ROI 的 CSS 宽高；`origin_dev = {roi.x, roi.y}`（k=1）。
- `scale:"device"` → 设 `k = dpr`：`origin_dev = {floor(roi.x*k + 0.5), floor(roi.y*k + 0.5)}`（最近取整，.5 向上），图像宽高 = 图像头实际值，实测为 `floor(roi.width*k) × floor(roi.height*k)`（**不是** Chromium 的最近取整/对齐加宽）。
- 适配器把整数 CSS 裁剪矩形原样交给 `page.screenshot({type, clip, scale, caret, quality?})`，不做 Chromium 的“四分之一设备像素内缩”或“末列加宽”；`origin_dev` 与宽高如实报告实测起点与大小，宿主按 COORDINATES.md 的公式换算。

实测样本（原始 Playwright 截图与适配器测试双重覆盖）：

| DPR | 视口 | ROI (CSS) | scale | 图像尺寸 | origin_dev |
|---|---|---|---|---|---|
| 1 | 1280×720 | (781,361,8,8) | device | 8×8 | (781,361) |
| 1.5 | 1280×720 | (0,0,100,100) | device | 150×150 | (0,0) |
| 1.5 | 1280×720 | (100,0,50,20) | device | 75×30 | (150,0) |
| 1.5 | 1280×720 | (781,361,241,241) | device | **361×361**（Chrome 风格会得 362×362） | (1172,542) |
| 1.5 | 1280×720 | (781,361,8,8) | device | 12×12 | (1172,542) |
| 1.5 | 1280×720 | (781,361,8,8) | css | 8×8 | (781,361) |
| 2 | 1000×700 | (780,380,220,120) | device | 440×240 | (1560,760) |
| 1.1 / 1.25 / 2.33 | 1280×720 | (781,361,241,241) | device | 265 / 301 / 561 | (859,397) / (976,451) / (1820,841) |
| 2.33 | 1280×720 | (0,0,1,1) / (0,0,10,10) | device | 2×2 / 23×23 | (0,0) |

（1.1/1.25/2.33 行为探针实测；适配器测试固定覆盖 DPR 1、1.5、2，含像素颜色与宿主换算点中控件的断言。）

像素色块测试（PNG 在测试内解码，不依赖外部库）：红/绿/蓝三块 (200,30,40)/(20,180,60)/(30,60,220) 位于 CSS (0,0)-(200,200)，1 CSS px 蓝块位于 (781,361)；DPR 1.5 下 (781,361,241,241) device 图像左上像素实测为蓝色（设备原点 (1172,542) 落在蓝块内），`(0,0,100,100)` 四角为红色；DPR 2 下 `(780,380,220,120)` 裁剪按宿主公式把控件中心图像像素 `(160,120)` 换回 CSS `(860,440)` 后点击命中 `#geo-a`，而把图像像素原样当 CSS 坐标点击不命中。JPEG 只验证 SOI/头尺寸与 geometry/format 一致。

## 7 candidates 与 eval（主世界、受控语义）

- `eval` 与 Chromium 完全相同：`expr` 为 CSS 选择器（非法 → `invalid_request`），`args` 只能取白名单属性（`tagName/id/className/innerText/textContent/value/checked/disabled/hidden/href/src/type/name/placeholder/role/ariaLabel/title/visible/rect`），最多 64 个匹配，文本截到 2000 字符。**在页面主世界执行**，因此只在受控页面上可信；页面可以重定义 DOM getter 影响读数。
- `candidates` 复用 Chromium 的筛选逻辑（`body *` 中排除 `a/iframe/form[action]/[disabled]` 内元素；宽高 ≥8；整个框落在 ROI 内；button/text input/textarea/role=button/role=checkbox 或 pointer 且父级非 pointer；`elementFromPoint` 命中自身/后代；`checkVisibility({checkOpacity:true, checkVisibilityCSS:true})`；文本不为 reset；最多 128 个；`object_id` 在同一文档内稳定；`generation=epoch`）。响应带 `epoch/revision/captured_ns/viewport/roi`（ROI 为实际列出的 CSS 矩形），前后 scene 变化 → `scene_changed`。坐标是视口 CSS 绝对像素。与 Chromium 的差异仅在于同样运行于主世界、且 `elementFromPoint`/`getBoundingClientRect` 可被受控页面脚本改写。

## 8 与 Chromium 适配器（browser/adapter.mjs）的差异

| 维度 | Chromium 适配器 | 本 Firefox 适配器 |
|---|---|---|
| 场景/观察通道 | CDP `hr-isolated` isolated world、私有闭包、仅隔离世界的 `Runtime.addBinding` | 主世界 `addInitScript` + 非隔离 `exposeBinding("__hrSignal")`；页面可读取/伪造 |
| 场景/焦点/标题/变更读数的抗篡改 | 页面 main world 无法伪造 | 仅受控页面；页面脚本可篡改 DOM getter 或直接调绑定 |
| 自身输入过滤 | 隔离 world 计数 + `fill` clear-watch 逐事件核对 | 主世界计数；`fill` 预留 1 个 own 吞掉清空产生的 Delete keydown |
| 来源 allowlist | 无（由调用方给 `--url`，不加来源限制） | 启动前+运行期 fail-closed：`--allow-root` file 树 / `--allow-origin` http(s) origin |
| `file://` 导航越界 | 不适用 | route 不拦截（实测）；`framenavigated` 提交后检测 → 立即 estop+关闭；file 子资源越界不可拦截（残留） |
| 重定向越界 | 不适用 | 直接请求 route 中止；重定向跳转 Firefox 不走 route（实测），由 `page.on("request")` 立即 estop+关闭，跳转可能已到达服务器（残留） |
| 弹窗 / WebSocket / 下载 / 崩溃 | 未限制 | 弹窗→estop+关闭（目标可能已开始加载）；WebSocket→estop+关闭（探针实测 upgrade 可能已到对端）；下载取消+日志；页面崩溃/关闭/浏览器断开→estop+关闭。均为代码路径/探针，未纳入自动化用例。 |
| 截图对齐 | Chrome 设备像素对齐（起点四分之一设备像素内缩、末列可能加宽） | 原样传递整数 CSS clip；实测 `origin_dev=round_half_up(roi*k)`、尺寸=`floor(w*k)`（图像头为准） |
| 运行时视口/DPR/焦点变化 | 有浏览器窗口 resize/CDP 路径并由专门测试覆盖 | 代码支持；headless 下无法触发（`blur()`/`resizeTo()` 空操作），运行期变化未测；启动时 viewport/DPR 已实测 |
| 引擎 | Chrome/Edge（CDP） | Firefox（Playwright Juggler） |
| 协议表面 | 14 ops / 6 events / 2 formats / 2 scales | 相同（诚实声明项均已实现并测试；`user_input` 外部正路径未测） |

## 9 已实测证据

- 环境：Node v24.20.0、`playwright-core` 1.66.0、Playwright Firefox 162.0（`browser.version()="162.0"`，运行页面 UA token `Firefox/162.0`）、Windows NT 10.0.26300.0、headless。
- 命令：`node --test browser/firefox-adapter.test.mjs`（2026-12-30 复核修订后连续两次整跑均全绿）：**tests 30 / pass 30 / fail 0 / cancelled 0 / skipped 0 / todo 0，退出码 0，最近一次 duration_ms = 77358.9018（另一次 107744.0232）**（复核前 29 项整跑 87701.6906 / 80056.347 ms）。测试文件另起一个 Playwright Firefox 独立核验 `caps.engine.version` 与 `Firefox/<version>`（不依赖适配器自报常量）。
- 覆盖要点：hello/caps（实际 Firefox 版本、ops/formats/scales/events 精确声明）；scene/eval/candidates（含 ROI 整框过滤、稳定 id、selected）；14 项 act 的可观察性（点击/双击/hover/virtual_click/focus/键盘按下保持释放/fill/scroll/move+restore/drag 步数与起终点）；rejected 不触碰设备（指针计数与页面输出未变）；epoch 失效（标题变化、同 URL reload、同文档 hash、新 URL 文档，旧 act `epoch_mismatch` 且页面未动）；revision 失效（DOM 文本变化不改 epoch、旧 revision `revision_mismatch` 且未动，新 revision 可执行）；capture ROI/DPR/像素色块/JPEG/参数校验/scene_changed；DPR 1.5 与 DPR 2+自定义视口几何与宿主换算点中；release 不等 hold；cancel 只撤排队；ttl 过期；estop 锁存/中断/真实释放；drag 被导航与 estop 中断的三态回执与按钮释放；启动拒绝（缺 URL、越界 file/http、非法 allow-root/origin/viewport/headless+headed、默认根只允许同仓库 fixture；allow-root 内指向根外目录的 junction/符号链接被拒；含 NUL 使 realpath 报 `ERR_INVALID_ARG_VALUE` 的路径 fail-closed）；`bye` 退出 0；运行期 file 越界导航 estop+exit 1；HTTP allow-origin 允许页可驱动、越界导航被 route 中止且服务器 0 命中、同源重定向可跟随、跨源重定向跳转被立即捕获并 estop+exit 1、子帧越界被中止启动失败、同源子帧可加载；未知请求/坏行；浏览器进程与临时 profile 清理钩子（`after` 在 Windows 上真正断言无新增 `firefox.exe` PID、无新增 `playwright_firefoxdev_profile-*` 目录；非 Windows 只能断言 profile；绿跑通过）。
- 探针证据：`route` 不拦 `file://`；导航重定向跳转无 route 回调（日志序列 `request(/redir) → route(/redir) → response 302 → request(/secret) → response 200 → nav(/secret)`，目标服务器被命中 1 次）；WebSocket 探针（Firefox 162.0，本地 upgrade 服务器）`{wsEvents:1, reqEvents:0, upgrades:1}`——`websocket` 事件会触发，但 upgrade 握手已到达服务器，可能早于 estop；headless `window.blur()` 后 `document.hasFocus()` 仍为 true、`window.resizeTo()` 不改变 `innerWidth`；Firefox 清空输入框时产生 `keydown Delete` 而无 keyup；奇数 DPR 裁剪样本见第 6 节。
- 检查点文档记录设计取舍、失败-修复过程与残留风险：[checkpoints/2026-12-30-firefox-adapter.md](checkpoints/2026-12-30-firefox-adapter.md)。

## 10 未测项与限制

- **Host 进程集成（残余）**：Windows ARM64、Node v24.20.0、Playwright Firefox 162.0 下，直接以同一 `--url`、`--channel firefox`、`--allow-root` 参数启动本适配器可以完成 `hello/bye`。历史验证显示将它交给 `hr-host` 的 Windows Job 后，Firefox 在启动阶段退出 `0xC0000005`，Host 报 `browserContext ... closed`；把 `TEMP`/`TMP` 指向可写隔离目录后仍可复现。Chromium 适配器在同一 Host Job 中能启动。由于该边界尚未定位到安全、可移植的修复，Windows Host 现在在 spawn 前返回 `capability_unavailable: firefox_host_job`，不会把不兼容启动误报为可用。后续仍需在不放宽 Job 回收语义的前提下验证 Firefox 子进程兼容性，再恢复 Host 端到端路径。

- 有头模式（`--headed`，真实窗口焦点/遮挡/OS 输入）、`--user-data-dir` 持久 profile 分支、非 Windows 平台。
- 运行期焦点/可见性/视口/DPR 变化（原因见第 4 节）；失焦中断 drag 的代码路径与 epoch 校验同在，但 headless 无法让 `hasFocus` 变 false，未实测。
- `user_input` 的外部真实用户输入正路径（headless 无法注入受信任 OS 输入）；只验证了适配器自身输入被 own 计数吞掉（含 fill 的 Delete）。
- 弹窗、WebSocket、下载、页面崩溃/被关闭/浏览器断开、`data:`/`blob:` 导航、form POST 等只有代码路径或探针（WebSocket 事件已由探针证实会触发，但 upgrade 在 estop 前已命中服务器 1 次；弹窗目标也可能在关闭前被联系），未纳入 30 个自动化用例。
- 「越界非导航子资源被 abort 并继续运行」的 route 分支、`candidates` 的 `scene_changed` 边界、`planAct` 窗口内场景变化、浏览器 up 失败路径未单独测试。
- 符号链接/联接逃逸只在**启动**校验有测试（Windows junction + 非 ENOENT/ENOTDIR 的 realpath 错误）；运行期导航到链接目标、以及 allow-root 内链接指向根内文件的成功路径未单独测试。
- `file://` 越界子资源、重定向跳转与 WebSocket 握手的网络前置阻止、WebRTC/Service Worker/Worker 等非 route 通道、WebSocket 允许路径（本适配器一律拒绝）。
- JPEG 像素内容（仅头/尺寸/格式）、`caret:"hide"` 的视觉验证（接受参数并截图成功）、高 DPR 非 1/1.5/2 的适配器级测试（探针覆盖 1.1/1.25/2.33）、HTML5 原生拖放（本适配器只验证 pointer 事件；Chromium 测试另有原生 drag/drop）、复杂键盘布局/输入法/多按钮组合。
- 集成/健壮性：Host 已能传递 `device.channel`、`device.allow_roots`、`device.allow_origins`，但上面的 Windows Job→Firefox 启动崩溃仍未解决。Windows `hr-host` 现在在派发前返回 `capability_unavailable: firefox_host_job`，因此不会启动这个已知不兼容的子进程；直接适配器仍须显式启用并传 `--url`（按需 `--allow-root`/`--allow-origin`），并把 Host 集成视为未验收。默认 `npm test` 已纳入 browser-free 合同测试，但仍不自动启动 Firefox。没有 Chromium 式的浏览器进程树枚举 + 强杀兜底：`shutdown` 在 `browser.close()` 5 s 未返回后直接退出，依赖 Playwright/Node 退出或 Host 的 Windows Job 回收（绿跑无残留，但该兜底路径未单测）。
- 缺 Firefox 时的测试行为：测试没有 skip/todo 守卫，`firefox.launch` 在 `before` 钩子报错（整轮失败）；需先 `npx playwright install firefox` 或准备 Playwright 浏览器缓存。

## 11 对现有行为的影响与回滚

- 受益方：需要在受信任 fixture/allowlist 页面上使用第二浏览器引擎（Firefox）做适配器协议验证的操作者与测试。
- 必须保持不变的行为：协议线格式与错误码、epoch/revision 语义、act 三态与不重放、estop 锁存与释放、release/cancel 语义、现有 Chromium 适配器与 Host 构建。Firefox 适配器仍是独立协议子进程；直接适配器的协议行为保持不变，Windows Host 对未验收的 Firefox 路径在派发前明确拒绝。
- 回滚：删除新增的 5 个文件（`browser/firefox-adapter.mjs`、`browser/firefox-adapter.test.mjs`、`browser/firefox-fixture.html`、`docs/FIREFOX-ADAPTER.md`、`docs/checkpoints/2026-12-30-firefox-adapter.md`）即完全回退；无 lockfile/Cargo 改动。
- 取舍与剩余风险：用“白名单 + 越界即 estop/关闭 + 文档化残留”替代 Chromium 的隔离世界完整性；在主世界读取与输入语义下，任意不可信页面都可能绕过读数校验——这是明确不支持的使用场景，而不是待修 bug。


