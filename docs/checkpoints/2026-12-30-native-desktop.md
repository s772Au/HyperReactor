# 2026-12-30 原生 Windows 桌面适配器（真实 Win32 输入）检查点

分支：`feat/native-win32-desktop`。当前 rebase 后基线/merge-base 为 `3306b46`（对应提交 `45a3dc6` 的父/merge-base；历史原始工作树基 `24e3dfe`；第一轮文档曾以 `f6800f3`/`f71e52a`/`04a0bb2` 为基线；如之后再次 rebase，以当时父提交/merge-base 为准）。
工作树：`public-native-desktop`。范围：仅 `desktop/native/**`、`desktop/native.protocol.test.mjs`、本检查点。
未修改 `desktop/adapter.mjs`、`desktop/README.md`、`package.json`、任何 Rust 文件或开放 PR 文件；未创建 PR。

## 背景与目标

`docs/checkpoints/2026-12-29-trigger-directions.md` 指出：现有内存合成窗口
（`desktop/adapter.mjs`）和只读隐藏窗口观察器（`kernel/examples/desktop_window.rs`）
都不做真实 OS 输入，缺口是受控窗口下的目标、焦点、多屏缩放、键盘布局、
组合键以及拖动中切换窗口/急停后的按键与指针归属。本次交付一个可选的真实
Windows 桌面 stdio 适配器，补上受控自有窗口上的真实 `SendInput` 键鼠、
DPI/几何场景失效、GDI 截图、失焦/拖动中断与真实释放验证。

## 交付文件

| 文件 | 内容 |
| --- | --- |
| `desktop/native/adapter.mjs` | Node 协议层：`hyperreactor-adapter/1` NDJSON、排队、cancel/release/estop/TTL、三态回执、epoch/revision、DTO 映射、helper 子进程封装；第二轮修复在途 helper 输入命令的三态竞态；第三轮 restore 专用 `restore_move` 命令与 R3/R4 修复；最终 `rawCall`/`backendStep` 增加旧 generation 回执不回滚保护。 |
| `desktop/native/helper.ps1` | 持久 Windows PowerShell 5.1 启动脚本；`Add-Type` 只编译一次 `helper.cs`。 |
| `desktop/native/helper.cs` | C# P/Invoke helper：per-monitor DPI awareness v2、窗口采样、`SendInput` 键鼠（点击/拖动起点合并为一次 move+down 批量）、GDI `CopyFromScreen` 截图、20 ms 监控线程、自有唯一标题 fixture 窗口、失焦/几何变化自动释放、退出清理与光标/前台恢复（尽力而为）；状态事件带 `held`；普通 move/move_down/wheel/button_down 目标矩形/指针检查；仅 restore 通道 `input restore` 允许回到目标外的原指针（仍受前台/存活/epoch/estop 门禁）；fixture `blur`/`park` 测试触发。 |
| `desktop/native/native.test.mjs` | opt-in 原生测试（`HRT_TEST_NATIVE_DESKTOP=1`）；默认跳过，绝不创建窗口或注入输入；独占桌面临时锁（锁获取失败不泄漏临时目录）、requested 坐标优先的证据核对与受限重试；含锁 fail-fast 无残留与 `move restore:true` 目标外回移用例（仍为 4 个 test，扩展现有 test 1/test 2）；前台恢复为 advisory，restore 断言以 act 时 helper 记录为准。 |
| `desktop/native/README.md` | 启动参数、协议能力、安全语义、`device.kind=stdio` 配置示例（绝对本地路径占位）、独占桌面要求、已验证/未验证边界与残余风险。 |
| `desktop/native.protocol.test.mjs` | 默认离线协议测试；只用内存假 backend 与注入时钟，不启动 PowerShell、不建窗、不碰真实鼠标键盘；原 19 项保留 + 4 项在途竞态回归 + 1 项 restore 专用通道/边界回归 + 1 项旧 generation 回执不回滚回归 = 25 项。 |

## 实现要点与安全语义

* **目标固定**：启动参数三选一 `--title <唯一标题>`、`--process <唯一进程名>` 或
  `--owned-fixture`（只创建并驱动 helper 自己的唯一标题测试窗口）。目标 HWND/PID
  只在 helper 内部，不上 wire；wire 的窗口身份固定为 null/1，其它值 `wrong_window`。
  `--fixture-log`/`--fixture-trigger`/`--fixture-step-delay-ms` 仅允许搭配
  `--owned-fixture`，是测试私有通道。
* **真实输入**：`SendInput` 键盘虚拟键与鼠标绝对移动/按钮/滚轮；helper 进程与
  线程设置 per-monitor DPI awareness v2。所有注入步骤在 helper 输入锁内先重新采样
  目标：必须存在、可见、非最小化、前台是配置目标且 epoch 匹配；点击/拖动起点把
  移动与按下合并为一个 `SendInput` 两项批次。`hold_button`、move+down、普通 move 与
  wheel 检查请求点/指针在配置目标 client rect 内，否则拒绝 `out_of_viewport`，避免
  注入到别的窗口。
* **restore 专用通道（R2/M2 修复）**：`move {at, restore:true}` 的主移动仍走普通
  `input move`（目标内检查）；回移使用仅由 adapter restore 分支发出的专用 helper
  命令 `input restore`（内部 action `restore_move`），wire 不能指定该 action；helper
  仍经 `GateLocked` 检查目标存活/可见/前台/epoch 与 estop 锁存，但不要求回移点在目标
  矩形内，因此原指针在目标窗口外时也能回到原位；恢复后指针可离开目标窗口。
  helper 日志把主移动记为 `action:"move"`、回移记为 `action:"move",restore:true`，
  两者 requested/cursor 可直接核对。`restore skipped` 仅用于原位置未知或场景/前台变化
  导致回移前校验失败。
* **场景**：`scene` 报告真实标题、前台、可见性、client rect 与 `GetDpiForWindow`
  （`viewport = ceil(client/dpr)`，`dpr = dpi/96`）；标题/焦点/可见性/最小化/尺寸/
  原点/DPI/销毁任一变化都会递增 epoch/revision、发 `scene` 事件并使旧 epoch 失效。
  目标销毁先发无 viewport 的 scene 事件，再发 `estop{reason:"target destroyed"}`。
* **排队与抢占**：`act` 串行；`release`/`estop` 不排队等在途 sleep 或队列后面；
  `cancel` 只撤回未开始项；`ttl_ms` 过期在触碰设备前拒绝 `expired`；`estop`
  向 helper 发 `stop` 锁存并释放全部 held，锁存到进程退出，之后 act 一律
  `rejected/estop`，`hello/scene/capture/release` 仍工作。
* **三态（第二轮修复，后续复核确认）**：所有校验/两次场景检查在第一个设备步骤之前；
  任何设备类 helper 命令（`move`、`restore_move`、`move_down`、`button_down`/`button_up`、
  `key_down`/`key_up`、`wheel`、`focus`）在交给 helper **之前**就把 job 标记为可能已
  触碰设备。命令已发出但 success 回执未到时遇 `estop`/`bye`/EOF/helper 断流或退出/
  失焦/场景变化，回执一律 `uncertain`（保留 code 与 detail，detail 说明
  `helper <action> command was already issued and its outcome is uncertain`），
  `started_ns` 为首个设备步骤前、`finished_ns` 为回执时刻（真实时钟下 started<finished）；
  并立即用回执清理释放该命令预登记的按键/按钮（helper `stop`/`shutdown` 同时释放
  全部 held）。只有在尚未发出任何设备命令，或 helper 明确回执“注入前拒绝”且本 act
  之前没有成功步骤时，才回 `rejected`（`started_ns==finished_ns`）。`SendInput`
  失败（首个按下命令 `sendinput_failed` 时 detail 如实写 `was not pressed`，不再称
  `was released`——R3）、批量部分成功、helper 超时/退出、失焦、estop、并发 release
  实际抬起在途键/按钮、拖动中 epoch 变化、已确认步骤后的注入前拒绝都返回 `uncertain`；
  只有全部步骤 helper 报成功才 `applied`。不自动重放。
* **拖动中断**：每步移动前、最终松开前重新采样并复核前台/epoch；失焦时 helper
  监控线程先实际抬起按钮并递增 generation，随后 adapter 回 `uncertain`，detail
  写明 `after N of M steps`、是否到达终点、按钮是 `released` 还是
  `not confirmed released`；后续步骤立即停止。
* **清理**：`bye`/EOF 退出前释放全部 held、关闭自有窗口、`SetCursorPos` 恢复启动
  时光标（带重试）并尽力恢复原先前台窗口（仅 `--owned-fixture` 模式），helper
  进程随 adapter 退出；未持有输入时 `release` 只回实际抬起项（空数组）。
* **验证中发现并修正的缺陷**：
  - 首轮真实探针发现 helper 鼠标按钮 down/up 布尔参数写反，已修正并在最终实跑中确认
    mousedown 先于 mouseup、退出后无残留按键；同时 click/drag 起点合并为原子 move+down。
  - 独立复核 R1 发现 S1（在途 input 命令 estop/bye 误报 rejected）与 M1（并发文档/断言）；
    第二轮修复后 R2 复核确认 S1/M1 已修复。
  - 独立复核 R2 发现 M2（L8 的 helper move 目标矩形检查拦掉了 restore 回移，当原指针
    在目标窗口外时回执 applied 但 detail 报 `restore skipped: the requested point is not
    inside the configured target`，helper 日志只有一次目标内 move）。第三轮以专用 restore
    通道修复，并补离线/原生测试；修复后 R3 复核确认原探针回移到目标外原位置。

## 独立复核历史、失败日志披露与各轮修复

### R1（第一轮复核，仓库外记录）

结论 FAIL：阻塞 S1（在途 helper 输入命令竞态误报 rejected）、中等 M1（原生测试并发敏感、
文档未明确要求独占、测试无互斥）；另列 L1–L9。第二轮处理：

| 项 | 处理 |
| --- | --- |
| S1 | `backendStep` 在命令交给 helper 前置 `job.touched=true`；`confirmedEffect` 唯在 helper `ok:true` 后为真；`refuseOrFail` 仅 helper 明确注入前拒绝且无先前成功步骤时清除 touched 回 `rejected`；`claimedStep` 发出前预登记资源，中断时立即 `release` 并确认实际 held；`ActAbort` 记录 `abortedPending` 并在 detail 标明命令已发出、结果未知。覆盖 move/click/drag/press/key_down/key_up/hold_key/hold_button/scroll/focus 与原子 move_down；复核两个 repro 脚本均输出 `uncertain`、held 为空。 |
| M1 | 原生测试增加临时锁 fail-fast 并提示独占空闲桌面；README/检查点明确不得与另一个 native 测试/桌面自动化/活跃用户并发；证据先按 helper input 日志 requested 与 fixture 事件、cursor 二次核对；仅 `applied` 且重新确认自有 fixture 仍前台时对受干扰证据重试（最多 3 次），rejected/uncertain 不重试。 |
| L1/L2/L4/L6/L8 | 基线更新（见上，最终当前为 `3306b46`）；删除 `dpi==systemDpi` 强断言；state 事件带 held 并同步 adapter；helper ready 30 秒超时；helper move/wheel 目标检查（move 检查随后引入 M2，见下）。 |
| L3/L5/L7/L9 | README 补充：退出前台恢复仅 owned 模式；原生未实跑项；helper 同步 capture 会延迟 stop/release 实际抬键；Add-Type 是否闪控制台未实测。 |

### 失败日志披露（不掩盖）

* 独立复核 R1 首次原生运行与 lead focused 门禁并发：**2 pass / 2 fail**（test1 `foreground false`；test2 等 click mousedown 超时）；日志保留在复核记录中。
* 独立复核 R1 第二次原生运行（同机另有门禁/桌面自动化进程）：**3 pass / 1 fail**（test4 在旧 `native.test.mjs:516` 等 `input move_down` cursor ±2 超时；fixture 日志显示拖动实际执行了 mousedown/多步 mousemove/mouseup）。日志保留在复核记录中。
* 本实现首轮开发中的非独占运行也曾 **3 pass / 1 fail**（并发指针移动导致 click mouseup 坐标断言失败）；lead 门禁与复核并发时 2/4 失败已由 lead 指认。
* R1 修复后本实现独占重跑均 **4/4 pass、attempts=1**；R2/R3 复核在确认独占的桌面也分别得到 4/4（R2）与产品断言通过的结果。
* 独立复核 R2 结论 **FAIL（仅因 M2 回归）**：S1/M1 已验证修复，但 R2 的新真机探针 `repro-native-move-restore.mjs` 确定性复现 M2——回执 `applied` 但 detail `pointer moved; restore skipped: the requested point is not inside the configured target`，helper 输入日志只有目标内一次 move。该失败证据保留在 R2 复核记录中，未删除/掩盖；第三轮修复后该探针输出见下节，本实现独占重跑 4/4 pass。
* 独立复核 R3 结论 **PASS**；R3 的 3 次完整原生独占尝试为 **3 pass / 1 fail**：test1 两次失败于 `foregroundRestored=true` 硬断言（exitLog `released=[]`、`failures=0`、`cursorRestored=true`，前景恢复被 OS 前台锁/原窗口拒绝；test1 单独重跑通过），test2 一次失败于较早的 parked 精确点断言（外部指针漂移，实际 restored to 2943,1658，仍在目标外且产品 restore 正确）。R3 同时实测桌面非 idle（700 ms 内指针漂移 `(1288,259)→(1311,237)`）。上述失败日志保留在 R3 报告（`reviews/2026-12-30-native-desktop-r3.md`，仓库外）中未掩盖。
* 最终稳健化后本实现独占重跑见下节 **4/4 pass、attempts=1**。

### R2（第二轮复核，仓库外记录）与第三轮修复

| 项 | 处理 |
| --- | --- |
| **M2（阻塞）**：`move restore:true` 回移被 helper 新目标矩形检查拒绝 | 新增 helper 专用命令 `input restore`（adapter 内部 `restore_move`，仅 restore 分支发出；wire 无法选择）：`HandleRestoreMove` 经 `GateLocked` 检查 estop/目标存活/可见/前台/epoch，但允许目标外回移点；普通 `input move`/`movedown`/`wheel`/`button_down` 仍保留目标矩形/指针检查。adapter restore 分支改用 `restore_move`；`restore skipped` 仅用于原位置未知或回移前场景/前台变化。 |
| R2 锁 fail-fast 临时目录泄漏 | `NativeSession` 构造不再 `mkdtemp`；`start()` 在取得独占锁后才创建 tempDir/logPath/triggerPath，启动失败 catch 清理 tempDir 并释放锁；cleanup 对 null tempDir/logPath 安全。原生 test 1 新增模拟：写入存活外部 pid（process.ppid）为锁 owner → `blocked.start()` 立即拒绝、断言 `blocked.tempDir===null`、`blocked.child===undefined`、无新增 `hrt-native-desktop-*` 目录，然后移除模拟锁并正常运行。 |
| R3 `sendinput_failed` 文案 | `claimedStep` 收到 helper 明确 `sendinput_failed`（helper 仅在 SendInput 成功后把键/按钮加入 held）时清除 job.resource（不执行 release），设置 `notPressedNote`；detail 追加 `the <key|button> <name> was not pressed (SendInput failed before the helper added it to held)`；状态仍为 `uncertain`（SendInput 失败语义不变）。离线 tri-state 测试断言含 `was not pressed` 且不含 `was released`。 |
| R4 旧 generation 快照/回执回滚 held | `applySnapshot` 对 `reported < epoch` 的迟到快照直接返回；R3 进一步在 `rawCall` 与 `backendStep` 增加 `replyIsStale` 保护：回执 generation 小于当前 epoch 时忽略其 held/cursor，不再回滚内部状态；新增离线 stale-generation 回执回归测试。 |
| R1 基线号 | 本检查点基线保持当前提交 `45a3dc6` 的 merge-base `3306b46`（父提交/merge-base；历史基 `24e3dfe`/`f6800f3`/`f71e52a`/`04a0bb2` 说明保留；如之后再次 rebase 以当时 merge-base 为准）。 |
| R5/R6 | helper ready 30s 超时仅代码审查（无法在不改仓库情况下等待实测）；`scroll/wheel`、右/中键、`focus restore:true`、动态 DPI/几何/标题/隐藏/销毁仍未原生实跑，README 已如实列出（本轮新增 `move restore:true` 原生覆盖）；helper 崩溃/强杀无法抬键/恢复光标、capture 同步延迟 stop/release 仍为文档化残余风险。 |

**M2 修复后真机探针（复核脚本，独占运行，仅 helper 自有 fixture）**：
```text
probe cursor at start: {"x":20,"y":20} helper cursorBefore: {"x":40,"y":40}
fixture state: origin=1032,532 width=880 height=520 dpr=2 epoch=1 foreground=true
startCursor inside target? false helper cursorBefore inside target? false
move restore receipt: {"type":"act","id":3,"status":"applied","detail":"pointer=200,200; pointer restored to 40,40","started_ns":769754000,"finished_ns":778981000}
helper input entries: [{"kind":"input","action":"move","t":49,"requested":{"x":1232,"y":732},"cursor":{"x":1232,"y":732},"epoch":1},{"kind":"input","action":"move","restore":true,"t":54,"requested":{"x":40,"y":40},"cursor":{"x":40,"y":40},"epoch":1}]
bye reply type: bye adapter exit: {"code":0,"signal":null}
```

### R3（第三轮复核，仓库外记录）PASS 与最终稳健化

独立复核 R3 报告结论 **PASS**（M2 修复、S1/M1 保持、离线 24/24、R2 move-restore 探针通过；产品与修复项均通过，不阻塞合并）。R3 提出两项测试断言过严/环境敏感与 R4 仅部分修复：

1. **foregroundRestored 硬断言**：README/检查点明确光标/原前台恢复为 best-effort；R3 的 3 次完整原生独占尝试均为 3/4，其中 test1 两次失败于 `foregroundRestored=true` 硬断言（当时 exitLog `released=[]`、`failures=0`、`cursorRestored=true`，前景恢复被 OS 前台锁/原窗口拒绝），test2 一次失败于较早的 parked 精确点断言；test1 单独重跑通过。桌面当时存在外部指针活动（700 ms 内实测指针漂移），不满足文档要求的 idle exclusive desktop；失败日志保留在 R3 报告，未掩盖。
2. **restore 断言依赖较早 park 快照**：外部指针漂移时 adapter 正确回到 act 时实际 previous（如 2943,1658，仍在目标外），回执 `pointer restored to 2943,1658`，而非较早 park 的 (2794,1649)。
3. **R4 仅覆盖一半**：`applySnapshot` 已忽略旧代次，但 `rawCall`/`backendStep` 仍无条件同步 held/cursor；R3 仓库外脚本显示迟到的 gen-1 sample 回执可把内部 held 回滚为 `["Shift"]`、cursor 回滚为 (33,44)。未发现 wire 可见错误回执或安全影响。
4. 文档笔误：R3 发现 checkpoint 旧句误把确认轮次写为 R2，应为“修复后 R3 复核确认”；README R4 表述过度。

最终稳健化处理：

- **foregroundRestored 改为 advisory**：`native.test.mjs` 新增 `assertExitCleanup`，所有用例仍强制断言 `released=[]`、`failures=0`、`cursorRestored=true`、helper pid 记录/退出、`foregroundRestoreApplicable` 与 `foregroundRestored` 为 boolean；`foregroundRestored` 仅作为日志/记录（restored / best-effort refused by OS / not applicable），不再要求 OS 一定允许恢复原前台。
- **restore 断言以 act 时 helper 记录为准**：解析回执 `pointer restored to X,Y`，断言其等于 helper `input restore` 输入日志的 requested 坐标，该点在目标矩形外；helper input 日志恰有两条 `action:"move"`（主移动无 restore 且 requested 在目标内 + `restore:true` 回移 requested 在目标外）；不再要求回执坐标等于较早 park 快照，也不再要求回移 cursor 与 park 点逐字相等（cursor 作为 advisory 日志）；非 restore 越界 move 仍 rejected `out_of_viewport` 且无 helper input。
- **R4 完整保护**：`rawCall`/`backendStep` 通过 `replyIsStale(reply)` 在 `reply.generation < epoch` 时跳过 held/cursor 同步；`applySnapshot` 旧代次早退保留。新增离线测试：延迟的 gen-1 sample 回执（held Shift、cursor 150,120）在 gen-2 state 释放与 gen-2 sample（cursor 300,400）之后到达，断言内部 held 仍空、cursor 仍 (300,400)、scene epoch 2。
- **文档**：修正 checkpoint 笔误为“修复后 R3 复核确认”；README R4 改为 rawCall/backendStep + applySnapshot 均忽略旧代次；基线保持当前 `45a3dc6` 的 merge-base `3306b46`（如再 rebase 以当时 merge-base 为准）。

### 新增确定性测试（离线共 25 项，保留原 19 项）

在 `desktop/native.protocol.test.mjs`：原 19 项 + `DelayedBackend` 4 项在途竞态（estop 10 条 op 路径、bye/EOF、断流/helper 退出、三态边界）+ 1 项 restore 专用通道回归 + 1 项旧 generation 回执不回滚回归：

`DelayedBackend`（在 helper 侧先执行注入效果再延迟/拒绝回执）：
1. `estop while a helper input reply is pending returns uncertain and lifts the claimed input on every op path`：move、click、drag、press、key_down、hold_key、hold_button、scroll(wheel)、focus、key_up(先 hold_key) 共 10 条路径；断言 `uncertain/estop`、detail 含 estop 原因 + `helper <action> command was already issued and its outcome is uncertain` + 进度/释放说明、`started_ns<finished_ns`、held 清空、随后 `release` 返回 `[]`、延迟回执到达后不重放。
2. `bye and stdin EOF while a helper input reply is pending return uncertain, release the input and exit`：click、press、drag、hold_key 在途时 `bye` 回 `uncertain/estop`+`interrupted by adapter shutdown`、释放并退出 0、`bye` 仍回复；stdin EOF 同样 uncertain、无 bye 回复、退出 0。
3. `disconnect or unexpected helper exit while an input reply is pending returns uncertain, never rejected`：回执 reject 断流 → uncertain/internal、cleanup 释放成功、无残留、无重放；helper 执行 move_down 后退出（自身清理抬键、adapter 不能确认）→ uncertain/internal、detail `not confirmed released`、held 为空、estop/closed=1、无重放。
4. `tri-state boundary: explicit pre-injection refusal is rejected, but unknown outcomes and post-effect refusals are uncertain`：延迟的明确注入前拒绝 → rejected（started==finished）；同一拒绝回执未到前 estop → uncertain；drag 首步已确认按下后下一步注入前拒绝 → uncertain + 真实抬键。
5. `move restore uses a dedicated helper channel for an outside-target previous pointer`（R2/M2 回归）：`TargetBoundsBackend` 模拟 helper 对普通 `move`/`move_down` 的目标矩形检查；初始 cursor (10,10) 在目标 rect (origin 100,80 + 1000×600) 外 → `move {at:(10,10), restore:true}` applied、detail 含 `pointer=20,20; pointer restored to 10,10`、无 `restore skipped`；helper 调用恰好一次目标内普通 `move`（screen 120,100）与一次 `restore_move`（目标外 10,10），最终 cursor (10,10)；直接普通 helper `move` 到目标外仍 `out_of_viewport`；`restore_move` 在后台/旧 epoch/estop 下分别 `not_foreground`/`epoch_mismatch`/`estop`；wire 非 restore 越界 `move` 仍 rejected `out_of_viewport` 且未触发任何 helper input；编码断言 `input move ...` 与 `input restore ...` 分离。
6. `stale-generation helper replies do not roll back held or cursor state`（R3/R4 回归）：hold_key Shift 后延迟 gen-1 sample 回执（held Shift、cursor 150,120），期间 gen-2 state 事件释放 Shift；随后 gen-2 sample 回执 cursor (300,400)；释放旧 gen-1 回执后断言内部 held 仍空、cursor 仍 (300,400)、scene epoch 2，旧回执不覆盖新状态。

原生测试仍为 4 个 `test`（test 2 扩展，不新增顶层用例）：test 1 增加锁 fail-fast 无临时目录泄漏验证；test 2 增加目标外原指针的 `move restore:true` 验证（fixture distractor 先 `blur` 再 `park` 到目标外，`focus` 恢复前台后执行；断言 helper input 日志恰好两次 `action:"move"`：主移动无 restore + 回移 `restore:true`，回执 restored 坐标等于 act 时 helper restore requested 且在目标外，非 restore 越界 move 被拒且无 helper input；park 快照仅作 setup）；所有用例通过 `assertExitCleanup` 强制断言 released/failures/cursorRestored/helper pid/boolean，foregroundRestored 为 advisory 日志。

## 实跑命令与结果（最终稳健化后，2026-12-30）

环境：Windows 11 专业版 10.0.26300，宿主 ARM64（Snapdragon X Elite），单显示器；
Node.js 24.20.0（win32 arm64），Windows PowerShell 5.1（5.1.26100.10248）用
`Add-Type` 加载 C#；cargo/rustc 1.99.0。helper 自报 `monitorCount=1`、
`systemDpi=192`、物理屏幕 2944×1840；fixture 窗口 DPI=192（200%，dpr=2），
物理 client 880×520 → CSS viewport 440×260。

```powershell
node --test desktop/native.protocol.test.mjs
# 结果：tests 25, pass 25, fail 0（约 5.5 s；纯内存 backend，无真实输入）

node --test desktop/native/native.test.mjs
# 结果：tests 4, skipped 4, fail 0（未设 HRT_TEST_NATIVE_DESKTOP 时默认跳过）

$env:HRT_TEST_NATIVE_DESKTOP = '1'; node --test desktop/native/native.test.mjs
# 结果（独占空闲桌面，R3 稳健化后）：tests 4, pass 4, fail 0（约 11.6 s）；mapping attempts 均为 1；foregroundRestored 仅 advisory

node 'D:\\...\\reviews\\repro-native-move-restore.mjs'  # 复核 R2 探针（仓库外）
# 修复后：applied；detail pointer=200,200; pointer restored to 40,40；helper 日志两条 move（回移 restore:true）；exit 0
node 'D:\\...\\reviews\\repro-native-stale-held.mjs'   # 复核 R4 脚本（仓库外）
# R4 修复后：迟到的旧 generation reply 不覆盖 held/cursor；见下节
node 'D:\\...\\reviews\\repro-native-estop-race.mjs'   # 复核 R1 脚本（仓库外）
node 'D:\\...\\reviews\\repro-native-bye-race.mjs'    # 复核 R1 脚本（仓库外）
# 结果：两条 act 回执均为 uncertain（code estop），helper held 最终为空，分别释放 button:left / key:A

cargo check --locked --all-features --all-targets --manifest-path kernel/Cargo.toml
# 结果：exit 0（本轮只改 JS/文档/测试，未改 Rust；既有警告不变）

git diff --check
# 结果：无输出（clean）
```

### 独占原生测试关键 stdout（最终稳健化后 4/4 通过，attempts=1）

```text
[native] lock fail-fast verified: live foreign pid rejected start, no adapter/helper spawned, no temp directory left
[native] scene title=HyperReact native fixture b3782552c21b4aa3a2403b2b96f228bb dpi=192 dpr=2 client=880x520 viewport=440x260 origin=1032,532 monitors=1 systemDpi=192
[native] capture device png roi={"x":10,"y":10,"width":100,"height":60} frame=200x120 origin_dev=20,20 dpr=2 nonUniform=true bytes=439
[native] capture css jpeg=100x60 origin_dev=10,10; full device jpeg=880x520
[native] exit cleanup scene/capture: helper pid=26060 exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true [restored]; released=[] failures=0
[native] move css=(120.5,90.25) device=(241,181) screen=(1273,713) requested=(1273,713) cursor=(1273,713) fixture=(241,181) attempts=1
[native] click css=(160,110) device=(320,220) requested=(1352,752) cursor=(1352,752) fixture mousedown=(320,220) mouseup=(320,220) attempts=1
[native] keys press A hold_ms=25; key_down/up B; hold_key/key_up Shift; fixture received keydown/keyup for A,B,Shift
[native] drag start=(80,280) end=(240,280) steps=5; helper requested steps=5; fixture mousedown+step mousemoves+mouseup; attempts=1
[native] move restore: park snapshot=(2794,1649); act-time helper restore requested=(2794,1649) outside target; receipt restored=(2794,1649); helper moves main requested=(1273,713) + restore=true; cursor matched requested; non-restore out-of-viewport rejected without input
[native] exit cleanup input: helper pid=33120 exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true [restored]; released=[] failures=0
[native] held inputs before focus loss: key Shift + button left (fixture saw keydown Shift and mousedown left)
[native] fixture events observed right after focus change: ["mouseup:left"]
[native] focus loss: distractor foreground=true; scene epoch=2 foreground=false; helper released ["key:Shift","button:left"]; follow-up release returned []
[native] focus restored: scene epoch=3 foreground=true; move applied and fixture saw (120,140)
[native] exit cleanup focus-loss: helper pid=17044 exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true [restored]; released=[] failures=0
[native] drag focus loss: receipt=uncertain/epoch_mismatch; detail=the scene epoch is 2; after 1 of 19 steps; the destination was not reached; the button left was released; fixture mouseup at t=99; last requested x=1124 < destination x=1692; start cursor matched
[native] drag estop: receipt=uncertain/estop in 2 ms; detail=interrupted by estop: native test estop; after 1 of 19 steps; the destination was not reached; the button left was released; fixture mouseup at t=311; start cursor matched; log=estop (native test estop): released button:left
[native] exit cleanup drag: helper pid=33684 exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true [restored]; released=[] failures=0
✔ opt-in native: scene, actual DPI mapping, GDI capture and helper cleanup (1043.5143ms)
✔ opt-in native: real pointer, click, drag and keyboard input reach the owned window (1522.1017ms)
✔ opt-in native: focus loss lifts held keys and buttons and background acts do not inject (1358.4419ms)
✔ opt-in native: drag focus loss and estop return uncertain, report steps and really release the button (1468.6225ms)
ℹ tests 4 / pass 4 / fail 0 / skipped 0 / duration_ms 11550.0463
```

（临时 fixture 日志位于系统临时目录，未提交；上述仅保留测试 stdout 与 helper 自报摘要。
焦点丢失后 Shift keyup 到达新的前台（helper 自己的 distractor 窗口），因此释放以 helper 的
`state.released` 日志、adapter 后续 `release` 返回空数组与 fixture `mouseup` 为准；鼠标捕获使
mouseup 仍到 fixture。测试运行期间要求桌面独占；本轮独占运行无重试、attempts=1。
foregroundRestored 为 true 时仅记录；即使 OS 因前台锁拒绝恢复原窗口，清理断言仍只要求
released=[]、failures=0、cursorRestored=true、helper pid 退出与 foregroundRestored 为 boolean。）

## 本机实际验证了

* 自有唯一标题窗口为前台时才注入；后台 act 被拒 `not_foreground` 且无新输入日志。
* 锁 fail-fast 无临时目录泄漏：模拟存活外部 pid 作为锁 owner，会话启动立即失败且未创建 `hrt-native-desktop-*` 目录、未启动 adapter/helper。
* 真实指针移动：CSS (120.5, 90.25) → device (241,181) → screen (1273,713)；helper
  input 日志 requested 与 fixture `WM_MOUSEMOVE` 都匹配映射后坐标，游标读数二次核对一致。
* 真实 `move restore:true`：原指针经 helper 自己的 distractor `park` 到目标外；主移动
  requested=(1273,713)（目标内），回移 `restore:true` requested 在目标外；回执 detail
  `pointer=241,181; pointer restored to ...` 与 act 时 helper restore requested 相等且在目标外；
  非 restore 的越界 move 被拒 `out_of_viewport` 且无 helper input。
* 真实左键点击：fixture 收到 mapped `mousedown`/`mouseup`；真实键盘 `A/B/Shift` 的
  keydown/keyup 到达 fixture（`keyValue` 65/66/16）。
* 真实五步拖动：move_down（start）→ 5 个 requested 步进坐标均写入 helper input 日志并
  被 fixture 以带左键的 mousemove 观察到 → mouseup，receipt applied。
* 实际 DPI 映射：窗口 DPI 192、dpr 2、viewport 440×260；device PNG ROI 200×120
  origin_dev (20,20)，CSS JPEG 100×60，全屏 device JPEG 880×520，PNG/JPEG 头尺寸
  与 geometry 一致，GDI 截图像素非纯色。
* 失焦释放：helper 的 `state.released` 含 `key:Shift` 与 `button:left`（state 事件同时
  携带 held 快照），随后 `release` 返回 `[]`；失焦后再 `focus` 成功恢复前台并继续输入。
* 拖动中失焦：receipt `uncertain/epoch_mismatch`，`after 1 of 19 steps`，目的地未到达，
  按钮实际释放（fixture mouseup + helper state released + 无后续 move）；旧 epoch 失效。
* 拖动中 estop：receipt `uncertain/estop`，2 ms 内返回（不等 100 ms 步间隔），
  `after 1 of 19 steps`，按钮实际释放，后续 act `rejected/estop`，无自动重放。
* 退出清理：`bye` 后 adapter exit 0，helper 进程消失；所有用例通过 assertExitCleanup
  断言 `cursorRestored=true`、`released=[]`、`failures=0`、helper pid 与 boolean 字段；
  `foregroundRestored` 仅记录（本轮日志为 true [restored]）。
* 离线性：19 原项 + 4 在途竞态 + restore 回归 + stale-generation 回执回归 = 25 例全过；
  默认原生测试 4 例 skipped；复核 R1 repro、R2 move-restore 探针与 R4 脚本得到修复后结果。

## 本机未验证 / 边界

* 多显示器与混合 DPI：本机仅单显示器、单 DPI（192）。代码按虚拟桌面归一化绝对指针并
  声明 per-monitor DPI v2，但多屏缩放、跨屏拖动和跨屏 DPI 变化未实测。
* 键盘布局/IME：仅实测 A/B/Shift 的虚拟键投递；非美式布局、死键、IME 组合、
  Unicode 文本、AltGr 与长按自动重复未验证/不支持（`hold_key` 只发一次 keydown）。
* UIPI/提权窗口：未向管理员提权窗口注入（不测试）；高完整性前台可能阻止 `SendInput`，
  锁屏/安全桌面/部分 RDP 会话不可用，GDI 截图可能失败并报 `capture_failed`。
* 原生未实跑项：`scroll`/wheel、右键/中键、`focus restore:true`、动态 DPI/几何/标题/
  隐藏/销毁失效（由内存协议测试覆盖，未在真实 OS 执行）；Add-Type 是否闪控制台未实测；
  helper ready 30s 超时未实际等待验证。
* `--title`/`--process` 外部目标模式已实现但未在真实第三方窗口实跑；原生测试只驱动
  helper 自有唯一标题窗口，未触碰任何用户窗口；退出时前台恢复仅 `--owned-fixture` 模式。
* 截图不隐藏 caret（协议兼容接受 `initial`/`hide` 但不操作 OS caret）；CSS 缩放为双三次
  重采样而非像素精确；顶层遮挡窗口可能进入屏幕拷贝像素；滚轮按 40 CSS px 量化。
* 不支持 `dblclick`、`fill`、`hover`、`virtual_click`、`candidates`、`eval`，未声明这些能力。

## 残余风险

* helper 最后一次前台检查与 `SendInput` 之间仍有极小的不可消除竞态；点击/拖动按下把
  move+down 合并为一批并缩小窗口，但若用户恰在此瞬间切换前台，OS 可能把已插入事件
  送到新前台。helper 绝不重定向目标；下一步检查会拒绝并使 epoch 失效。
* restore 专用通道允许目标外回移点，但仅 adapter restore 分支可发出，且 helper 仍要求
  目标存在/可见/在前台、epoch 匹配、未 estop 锁存；wire 无法直接请求该通道，普通
  move/move_down/wheel/button 仍受目标矩形/指针检查约束。
* 原生测试必须独占空闲交互桌面；不得与另一个 native 测试/桌面自动化/活跃用户并发。
  并发指针/焦点活动仍可使证据采集抖动（锁只能检测本测试重叠）；helper 只在自有前台
  且目标内/显式 restore 点注入，前台丢失会失败/中断而非重定向。
* Windows 可能在 UIPI 等场景静默丢弃 `SendInput`；`applied` 只表示 OS 接受了所有步骤
  且前台/epoch 门禁通过，不证明目标应用实际处理了事件。
* helper 主循环同步处理命令：大窗口 `capture` 的 GDI/PNG/JPEG 编码期间，后续 `stop`/
  `release` 的 helper 侧实际抬键会被延迟（adapter 已立即 abort 并排队 stop）；原生测试
  未组合长 capture + 按住输入 + estop。
* helper 崩溃或被 Host Job 强杀时没有进程再发送按键 up 或恢复光标；adapter 只能发
  `estop` 并把回执标为 `uncertain`；helper 正常 stdin EOF 会自行清理。helper 启动等待
  已限 30 秒，超时 kill 并退出 2（超时路径仅代码审查，未实际等待验证）。
* 失焦空闲监听依赖 20 ms 轮询 + 注入前采样，空闲按住时失焦释放延迟约 20–40 ms。
* 光标/前台恢复是尽力而为；原生测试只把 foregroundRestored 作为 advisory 记录，不断言
  OS 一定允许恢复原前台；用户恰在清理瞬间继续移动指针时可能立刻再次偏移。
* helper 需要交互式未锁屏桌面与 Windows PowerShell 5.1（`Add-Type`、WinForms、
  System.Drawing）；非 Windows 或缺少 PowerShell 5.1 时 adapter 启动失败退出 2。

## 配置示例与回退

`device.kind="stdio"` 的完整示例（绝对本地路径占位、`--title`/`--process`/`--owned-fixture`）
见 [`desktop/native/README.md`](../../desktop/native/README.md)。测试私有参数
（`--fixture-log`、`--fixture-trigger`、`--fixture-step-delay-ms`）只用于自有 fixture，
不要写入生产配置。

回退：本交付不改既有行为；移除 `desktop/native/**`、`desktop/native.protocol.test.mjs`
与本检查点即可回到基线，原合成桌面与隐藏窗口观察器不受影响。

