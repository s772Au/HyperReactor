# 2026-12-30 Firefox 第二引擎适配器（受控来源）检查点

- 分支：`feat/firefox-adapter-20261230`；当前父提交（实际基线）= `e63a99fe6e8c8fa876cd2c2fa9d56af35987c184`（最终 rebase 后的 `origin/main`）。
- 交付（只新增以下 5 个文件，不修改任何既有文件/开放 PR 文件）：
  - `browser/firefox-adapter.mjs`（协议实现）
  - `browser/firefox-adapter.test.mjs`（真实 Firefox 测试，30 项）
  - `browser/firefox-fixture.html`（受控 fixture）
  - `docs/FIREFOX-ADAPTER.md`（运行、白名单模型、能力与差异、限制）
  - `docs/checkpoints/2026-12-30-firefox-adapter.md`（本文件）
- 本检查点记录：设计取舍、反例与失败-修复过程、复核修订、实测证据、未测项。不含本机工作树路径、其它本地私有路径或密钥。

## 1 设计取舍

1. **不假装有隔离世界。** Playwright Firefox 没有公开 Chromium CDP `hr-isolated` 的等价物；场景读取、MutationObserver/标题/焦点/可见性/输入信号、candidates/eval 全部放在页面主世界（`context.addInitScript` + `context.exposeBinding("__hrSignal")`），`__hrReadScene`/`__hrSetOwn` 定义为不可写/不可配置属性只降低误覆盖概率，不构成安全边界。因此明确只支持“受控、显式 allowlist 的来源”，绑定、own 计数、clear 过滤等语义都按“页面脚本可信”设计并写入文档；不以 Chromium 同等级处理不可信网页。
2. **以来源白名单 + 越界即停作为补偿控制，并 fail-closed。** 启动前校验 `--url`（文件须 realpath 后位于 `--allow-root` 树内；http(s) 须 origin 在 `--allow-origin`；其它 scheme 拒绝；默认 allow-root 仅为适配器所在目录 `browser/`，即同仓库 fixture）；运行中对 route 可见请求、`framenavigated`（含子帧）、`page.on("request")` 重定向跳转、新窗口、WebSocket、最终 URL 逐项校验。直接 http(s) 导航越界在 route 中 `abort` 并发 `estop`（测试断言越界服务器 0 命中）；file 越界导航、重定向跳转在 Firefox 无法预先阻止，检测到即 `estop` 并开始关闭浏览器，绝不继续驱动。`canonicalPath` 对非 ENOENT/ENOTDIR 的 realpath 错误 fail-closed（返回空 → 启动拒绝）；启动测试用 allow-root 内 junction 指向根外目录、以及含 NUL 字节触发 `ERR_INVALID_ARG_VALUE` 的 URL 验证。WebSocket/弹窗只能事后 estop，握手/加载可能已发出（见 §2.3）。
3. **笔记实测而非照搬 Chromium 的截图几何。** 实测 Firefox/Playwright 的 `scale` 行为后，`device` 缩放取 `origin_dev = round_half_up(roi*k)`、图像尺寸以图像头为准（实测 `floor(w*k)`），`css` 缩放取 `origin_dev = roi`；不做 Chrome 的 1/4 设备像素内缩或末列加宽。适配器把整数 CSS clip 原样传递并如实报告 geometry，宿主按 COORDINATES.md 换算。
4. **文档/修订/场景同步移植 Chromium 的状态机并处理主世界文档代际。** `framenavigated`（主帧）与每个新文档的 init `document` 信号都强制下一次 `syncScene` 推进 epoch/revision；同 URL reload、不同 URL 新文档、同文档 hash 都由测试覆盖。DOM 变更仅推进 revision（50 ms 合并）；标题变化与变更批次的 `lastDomEpoch/creditedDomEpoch/domPending` credit 规则沿用 Chromium。`readScene` 在导航期间对 `page.evaluate` 失败重试直至 2.5 s 期限；`documentChanged()` 重置每个文档私有的 `observedLayout/inputLayout`（Chromium 由 isolated context 重建隐式完成），并丢弃初始 `about:blank` 文档的 init/信号。
5. **act 语义完整移植，drag 中断信息更完整。** 校验窗口（act 开始、目标解析后）、队列、ttl、release 独立链、cancel 只撤排队、estop 锁存/立即释放、三态与不重放均与 Chromium 相同。任何 drag 中断（epoch 变化、estop、场景读取失败/超时、其它错误）都先经同一条 release 链松开按钮，再回 `uncertain`，`detail` 写明 `after N of M steps`、`destination was reached|not reached`、`<button> button was released|not released` 及原因；estop 中断 drag 不再只是笼统的 “interrupted”。
6. **Firefox 特有输入处理。** `fill` 清空非空输入框时 Firefox 会产生一次受信任 `keydown Delete`（探针与首轮测试泄漏均证实），适配器在 `ownEvents` 给 fill 预留 1 个 own 计数把它算作自身输入，act 结束时无论成功/失败都把 own 归零；不移植 Chromium 的 clear-watch。`dblclick` 用两次 down/up（第二次 `clickCount=2`）；`virtual_click` 用 `elementFromPoint(...).click()`（事件 `isTrusted=false`）；`focus` 用 `bringToFront()`（单页策略下 restore 记 `restore: no other page`）。
7. **测试策略。** 真实 headless Firefox 162.0；`hello.caps.engine` 另起一个 Playwright Firefox 独立对比 `browser.version()` 与 UA token；PNG 用测试内 zlib 解码核对像素色块；HTTP 用 127.0.0.1 临时端口服务器并计数；越界/重定向/子帧用例用 raw 子进程收集 `estop` 与退出码；进程与临时 profile 清理在 `after` 钩子断言：Windows 上真正断言无新增 `firefox.exe` PID（`leftoverFirefoxPids()` 返回空，否则失败），并断言无新增 `playwright_firefoxdev_profile-*` 目录；非 Windows 只能做 profile 断言（已注明）。避免访问外网、不触碰用户窗口/真实网站。

## 2 反例与失败-修复记录

### 2.1 探针阶段确认的 Firefox 反例（与 Chromium 不同，已写入正文与测试）

- **file:// 不被 route 拦截。** 探针里注册 `context.route("**/*")` 后导航到 `file:///C:/Windows/win.ini`，`route-seen-file` 为空，导航提交并触发 `framenavigated`。因此 file 越界只能是提交后立即终止（`framenavigated` → estop + 关闭），且 file 子资源越界不可拦截也不报告。测试 `a file navigation outside --allow-root stops the adapter at once` 断言 estop 原因与 exit 1。
- **导航重定向跳转不进入 route。** 探针日志：`request(/redir)` → `route(/redir)` → `response 302` → `request(/secret)`（无 route）→ `response 200` → `nav(/secret)`，目标服务器命中 1 次。修复：增加 `page.on("request")`，对带 `redirectedFrom()` 且越界的新请求立即 `violation` → `estop{reason:"source policy: redirected request outside the allowed sources: …"}` + `shutdown(1)`（`framenavigated` 保底）。测试改为断言“立即捕获并停止、exit 1、目标最多被联系 1 次”，不再错误声称网络前置阻止。
- **headless 下焦点/窗口尺寸不可触发。** `window.blur()` 后 `document.hasFocus()` 仍为 true；`window.resizeTo(640,480)` 后 `innerWidth/innerHeight` 不变（1000×600）。运行期焦点/视口/DPR epoch 变化代码存在（init 脚本监听 + `readScene` 每帧采样 + `applyScene` 比较），但列为未测；启动时 DPR 1/1.5/2 与自定义视口已测。
- **Firefox 清空输入框产生受信任 Delete keydown。** 首轮整跑 dialog/console 测试失败：`user_input` 事件泄漏 `{input:"keydown", key:"Delete"}`（发生在 `fill("")`）。探针只测了非空到非空的替换（没有 keydown），未覆盖清空路径。修复：`ownEvents("fill")=1` 并消耗之，act finally 归零。测试断言 `mainAdapter.messages` 全量无 `user_input`。
- **奇数 DPR 下 Firefox 裁剪与 Chromium 不同。** DPR 1.5、ROI (781,361,241,241)、`scale:"device"` 实测 361×361（`floor(241*1.5)`），Chrome 风格为 362×362；DPR 1.1/1.25/2.33 也吻合 `floor(w*dpr)`；`origin_dev` 用像素颜色验证为 `round_half_up(roi*dpr)`（如 (781,361)@1.5 → (1172,542)：ROI 左上图像像素实测为 (0,0,255) 蓝块）。

### 2.2 首轮实现失败与修复（首轮整跑 7 项失败，第二轮 1 项，第三轮全绿）

1. **启动即 `stale viewport snapshot` / `estop startup failed`（首轮 smoke）。** 旧文档的私有 `layout` 计数（如 2）与新文档从 1 重新计数比较，`syncSceneOnce` 误判过期；同时 `newPage()` 的初始 `about:blank` 文档 init 信号在绑定就绪后到达，提前触发空白场景。修复：`documentChanged()` 重置 `observedLayout/inputLayout/inputContext`；init 信号的 `document`/`scene`/`mutation` 携带 `document.URL`，`onBinding` 丢弃启动页不是 about 时的 `about:blank` 信号。
2. **fixture 初始 JSON 不是完整对象。** `#virtual-out` 初始为 `0`（`virtualBefore.count` 为 NaN）、`#pointer-out`/`#drag-out` 初始为 `{}`（`downs/ups/moves` 为 undefined → `dragBefore.moves` 等 NaN），导致点击计数断言、拖拽步数断言、拖拽 estop 轮询（永远等不到 `moves>=5`）与 drag 中断的 `downs + 1` 失败。修复：初始值写成完整 JSON 对象。
3. **Query 导航保留 hash。** 在 `#step1` 文档上设置 `location.search = "?page=2"` 得到 `…?page=2#step1`（不是 `?page=2`），测试事件正则/URL 断言过严；修复测试匹配 `?page=2(#step1)?` 与 `includes("?page=2")`。
4. **`hello` 回执没有顶层 `protocol`。** 协议字段在 `caps.protocol`；测试改为断言 `(await a.hello()).caps.protocol`。
5. **重定向测试的预期错误。** 首个实现断言 `blocked request outside the allowed sources` 与服务器 0 命中；实测 Firefox 跟随跳转后由 `framenavigated` 报 `main-frame navigation outside the allowed sources`。加入 `page.on("request")` 重定向检测后原因变为 `redirected request…`；测试接受 `/source policy/ + /outside the allowed sources/ + 目标 origin`，并允许目标被联系 ≤1 次。
6. **失败用例的 raw 子进程清理。** 首次失败运行后 after 钩子发现残留 `playwright_firefoxdev_profile-*`：断言失败跳过了等待退出，`finally` 直接 `child.kill()` 使 Playwright 来不及清理临时 profile。修复 raw 测试 `finally` 先等在途退出（8 s），再强制 kill；绿跑 after 钩子验证无新增 profile、无新增 `firefox.exe`。

### 2.3 独立复核 PASS 后的 7 条轻微问题修补（聚焦修订）

1. **检查点卫生/基线。** 基线为最终 rebase 后的父提交 `e63a99f…`；删除本机工作树相对路径行。
2. **文档措辞按实现限定。** `docs/FIREFOX-ADAPTER.md` 不再写“运行期每次请求/导航/帧/重定向都重新校验”；改为列明实际校验点与例外（`file://` 子资源不可拦截/不报告；`file://` 越界导航与重定向跳转只能检测后 estop+关闭，跳转可能已到对端），并把弹窗、WebSocket、下载、崩溃/断开、`data:`/`blob:` 导航、form POST 等标为仅代码路径或探针、未纳入自动化用例；删除“页面崩溃后重试（只断言 estop+关闭路径存在）”的虚假未测项。
3. **`canonicalPath` fail-closed。** 非 ENOENT/ENOTDIR 的 realpath 错误返回 `null`，`checkUrl` 以 `file path could not be resolved safely (realpath failed)` 拒绝（退出码 2）。新增测试 `startup refuses links that resolve outside --allow-root and realpath failures fail closed`：Windows 上用 `fs.symlinkSync(..., "junction")` 在 allow-root 内建指向根外目录的联接，URL 字面在根内但 realpath 落在根外 → exit 2 + `outside every --allow-root`；含 `%00` 的 URL 经 `fileURLToPath` 产生 NUL，`realpathSync.native` 抛 `ERR_INVALID_ARG_VALUE`（非 ENOENT/ENOTDIR）→ exit 2 + `could not be resolved safely`（修复前会按字面路径放行并启动浏览器）。
4. **`after` 钩子真正断言浏览器进程。** `waitForBrowsersToLeave()` 改为返回残留新 PID 的 `leftoverFirefoxPids()`；文件级 `after` 在 Windows 上 `assert.deepEqual(leftBrowsers, [])`（等待上限 60 s 后仍存活即失败），再断言无新增 profile 目录；测试头注释同步改写（非 Windows 只做 profile 断言，已注明）。绿跑通过。
5. **WebSocket/弹窗残留如实注明。** 复核探针与本轮本地复验（Firefox 162.0，127.0.0.1 upgrade 服务器）一致：`{wsEvents:1, reqEvents:0, upgrades:1}`——`page.on("websocket")` 会触发，但握手/升级可能已到达对端。文档/检查点注明 WebSocket 与弹窗只能事后 estop、对端可能已收到握手/开始加载；两者仍为代码路径/探针，未纳入 30 个自动化用例。
6. **缺 Firefox 的测试行为与集成边界。** 文档补充：测试硬依赖已安装的 Playwright Firefox（`npx playwright install firefox` 或已有浏览器缓存）；缺少时 `firefox.launch` 在 `before` 钩子报错，整轮失败而非跳过（无 skip/todo 守卫）。补充说明**未接入默认 Host 配置、`npm test`、Cargo 或 CI**；不支持 `--channel`；无 Chromium 式进程树强杀兜底（`browser.close()` 5 s 超时后直接退出，依赖 Playwright/Node 退出与 Host Job 回收；绿跑无残留但该兜底路径未单测）。
7. **未测项清单补齐。** 文档 §10 与本文件 §4 增列弹窗/WebSocket/下载/崩溃断开/`data:`/`blob:` 导航/form POST、越界非导航子资源 abort 分支、`candidates` 的 `scene_changed` 边界、`planAct` 窗口、浏览器 up 失败路径、运行期链接导航、缺 Firefox 行为与集成/兜底限制；符号链接/联接逃逸仅启动校验已测。
## 3 实测证据

- 环境：Windows NT 10.0.26300.0；Node v24.20.0；`playwright-core` 1.66.0（lockfile 既有）；Playwright Firefox 162.0；`--headless`。
- 最终整跑命令与结果（`node --test browser/firefox-adapter.test.mjs`）：

```text
ℹ tests 30
ℹ suites 0
ℹ pass 30
ℹ fail 0
ℹ cancelled 0
ℹ skipped 0
ℹ todo 0
ℹ duration_ms 77358.9018
EXITCODE=0
```

（复核修订后连续两次 30 项整跑全绿：最近一次 duration_ms 77358.9018，另一次 107744.0232；复核修订前 29 项整跑为 29/29、exit 0、duration_ms 87701.6906。）

- 30 个用例逐项覆盖（名称与 `browser/firefox-adapter.test.mjs` 一致）：engine/caps 独立核验；scene；eval/candidates；click/dblclick/hover/virtual_click/focus；press/key_down/key_up/hold_key/hold_button；fill/scroll/move+restore；drag applied（步数 8、起终点、pointerup 无按钮）；drag 参数拒绝未触碰设备；对象操作（occluded/unknown/toggle）；DOM 变更 revision 与 stale revision；标题 epoch 与 stale epoch；dialog/console 与无 `user_input` 泄漏；未知请求/坏行；capture 色块/ROI/JPEG/校验；capture scene_changed；reload/hash/query 三次 epoch 失效；DPR 1.5 场景/几何/像素；DPR 2 + 视口 1000×700 + 宿主图像↔CSS 换算点中；release 不等 1500 ms hold / cancel 700 ms hold / ttl 100 ms 过期 / estop 5000 ms hold；drag 被 hash 导航中断（`uncertain epoch_mismatch`，`after N of 5`，未到达，按钮 released，无后续移动）；drag 被 estop 中断（`uncertain estop`，`after 5 of 5`，到达，按钮 released，4000 ms hold 提前结束）；9 组启动拒绝（退出码 2、stdout 空）；allow-root 内 junction 指向根外目录被拒、含 NUL 使 realpath 报 `ERR_INVALID_ARG_VALUE` 的路径 fail-closed（退出码 2、stdout 空）；默认 allow-root + bye exit 0；运行期 file 越界导航 estop+exit 1；HTTP allow-origin 允许页可驱动 + 越界导航 route 中止（目标服务器 0 命中）+ exit 1；同源重定向跟随；跨源重定向跳转立即捕获+exit 1；子帧越界中止启动失败+目标 0 命中；同源子帧加载正常且主文档可驱动。
- 关键实测值：`caps.engine = {channel:"firefox", product:"Firefox/162.0", version:"162.0"}`（独立探针 Firefox 同值）；DPR 1.5 下 ROI (781,361,241,241) device → 361×361，origin_dev (1172,542)；DPR 2 下全视口 2000×1400；ROI (780,380,220,120) device → 440×240，origin_dev (1560,760)，图像像素 (160,120) 映回 CSS (860,440) 点中 `#geo-a`，原样使用图像像素 (160,120) 不点中；DPR 1.5 下 1 CSS px 蓝块在图像原点看到蓝色；DPR 1 下色块红/绿/蓝像素值近似 (200,30,40)/(20,180,60)/(30,60,220)。
- 探针输出（节选）：`route` 对 file 为空、重定向无 route；`hasFocus1 true`、`resize [1000,600] → [1000,600]`；截图实测（DPR 1/1.25/1.5/2.33）：ROI 241×241 device => 241 / 301 / 361 / 561；ROI 10×10@1.5 => 15×15、@2.33 => 23×23；ROI 1×1@2.33 => 2×2；全视口 device 仅实测 DPR 1（1280×720）、DPR 1.5（1920×1080）与 DPR 2 + 1000×700 视口（2000×1400）。
- 收尾：`git status` 仅 5 个新增文件；`git diff --check` 通过；提交后 `git push -u origin HEAD`；测试 after 钩子通过（Windows 上断言无新增 `firefox.exe` PID、无新增 `playwright_firefoxdev_profile-*` 目录；非 Windows 仅 profile 断言）。

## 4 未测项与剩余风险（同 docs/FIREFOX-ADAPTER.md 第 10 节，摘要）

- 有头模式、`--user-data-dir`、非 Windows；运行期焦点/可见性/视口/DPR 变化（headless 无法触发）；`user_input` 外部正路径；file 越界子资源；重定向与 WebSocket 握手、弹窗目标的网络前置阻止；WebRTC/Service Worker 等非 route 通道（WebSocket 一律拒绝）；JPEG 像素内容、`caret:"hide"` 视觉验证、HTML5 原生拖放、复杂键盘/IME；高 DPR 非 1/1.5/2 的适配器级测试。
- 弹窗、WebSocket、下载、页面崩溃/断开、`data:`/`blob:` 导航、form POST 等只有代码路径或探针（WS 探针 upgrades=1，握手可能先到对端；弹窗目标也可能在关闭前被联系），未纳入 30 个自动化用例；越界非导航子资源 abort 分支、`candidates` 的 `scene_changed` 边界、`planAct` 窗口、浏览器 up 失败路径未单测；链接逃逸仅启动校验已测（运行期链接导航未测）。
- 缺 Firefox 时测试在 `before` 硬失败（需 `npx playwright install firefox`）；未接默认 Host 配置、`npm test`、Cargo、CI；不支持 `--channel`；无 Chromium 式进程树强杀兜底（`browser.close()` 5 s 超时后退出，绿跑无残留但兜底路径未单测）。
- 最大剩余风险仍是产品定位本身：主世界观察/输入与页面脚本共享权限，受控页面若被第三方内容污染（外部脚本、外部资源、重定向、未拦截的 file 子资源）就可能绕过读数或安全假设。文档在开头、第 1/3/8 节与第 10 节反复明确：**不得用于任意不可信网页**；需要该等级隔离时使用 Chromium CDP isolated world 路径。
- 后续可做：Host 侧可选引擎接线与联合测试；运行期 resize/失焦的可测路径（例如有头驱动或协议扩展）；若 Firefox 未来暴露等价隔离 API 再替换主世界观察。