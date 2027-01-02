# 模型主动观察控制面（G-17 / G-20）

本文记录 P0 G-17「模型主动观察/切镜一等控制面」与随附 G-20 安全阀的最小落地。原始依据：W-P875、W-P917-925、U090 L7568、W-P153、W-P621-623；缺口评审 `design-gap-20261220.md` G-17/G-20。

## 1. 结论与边界

- 新增一等核心工具 `view`：模型在本轮调用它，为**本 Trigger 的下一次实际模型轮**预约一份观察配方（视角/ROI/FPS/格式/时间窗/预卷）。观察由现有 `PreRoll` 预卷、`media::Timeline`、编码线程池和 `ReadyStore` 生产，没有第二个调度器或第二套编码器。
- 只有显式 `view.enabled=true`、持有内核 `VIEW` 权限且本轮 Functions 核心菜单实际提供 `view`（`input.tools.core=true`）的模型轮才看到并执行 `view`；执行前按与本轮菜单相同的 offer 规则再次校验（`Recipe::offers_view` / `request_tools`），菜单不含 `view` 时直接构造 `FunctionArgsDone{name:"view"}` 也会被 `intent.refused{op:"view"}` 拒绝且不 arm。工具没有 target 参数，只写本 Trigger（精确 `Handle`）的状态，不会读取或改写其他 Trigger。
- `view` 接受后并不修改来源 Trigger 的配置：它只把一份 `ArmedView` 放进宿主内存；下一轮为该轮临时改写自己的 recipe 副本（去掉 `capture.feeds` 块，换成保留的 `VIEW_FEED_ID`），槽位绑定的 recipe 与其他轮次不变。
- 接受后，下一次实际交给模型传输层的 `ModelRequest` 只携带所选 view 的图（不再带配置的 capture feeds）；缺帧、几何未知、编码不足、路由不支持图像、预算会改动/截断 view 时，该轮在组装阶段显式失败（`AssemblyError::ViewUnavailable` / `UnsupportedModality` / `Denied`），**不发请求、不拿旧配方图冒充**。
- 默认一次即弃：`ttl_turns` 省略即 1（只服务下一次实际模型轮）；`ttl_ms` 省略取 `view.max_ttl_ms`（默认 5000，上限 60000）。可显式声明 `ttl_turns` 到 `view.max_ttl_turns`（默认 2，最大 8）。到期/轮次耗尽/版本变化/撤权/停发/场景换代/紧停都会失效并审计。
- G-20：view 图与其注解是**临时尾缀**。提交分支时去掉这些图片与其注解，只保留本轮其余后缀（指令、Timing、工具结果等）和一条短的省略说明 `[host] ephemeral view observation omitted from committed history: mode=…; format=…; window=…; source=Tn; round=R`。旧前缀节点仍是不可变 `CachePoint`，不改字节；本轮文本、工具调用、动作日志照常提交。
- 落地边界（未闭）：① view 只在 Functions 协议且 `input.tools.core=true` 时作为核心工具提供；Compact/Symbols 不发函数工具目录，`input.tools.core=false` 时即使 tail 写了 `view` 也不会进入菜单（函数尾工具只能是内核动作目录中的名字，`view` 不是），因此不能直接调用（Ring 2 默认 Functions 可用，专用入口即 `view`；没有增加宏步骤里的 view 动词）。② 接受 view 不会凭空再造一轮：它服务来源 Trigger 按既有调度/事件产生的下一次实际轮次；若来源没有下一轮，就没有可证伪的下一次载荷（TTL 到期会审计衰减）。③ `window.kind=preroll` 要求该 Trigger 当前有 `next_due_us`（周期/一次性定时），事件驱动来源无预定下一轮时显式拒绝，改用 `range`/`latest`。④ 未提供“显式归档干净帧到主线”的 opt-in；所有 view 都临时。⑤ ROI 不附带 512px 全局缩略图，只有所选裁剪图。⑥ 预设固定格式（见下表），不暴露任意编码参数（quality 用宿主 `device.capture_quality`，detail=high）。⑦ 兼容性：`capture.feeds[*].id = 4294967294`（0xFFFFFFFE）与 `CAPTURE_FEED_ID_OFFSET` 相或后等于保留的 view Feed 内部 id 0xFFFFFFFE，**无论 `view.enabled` 与否**都被 `contract::validate` 以 `capture.feeds.id.alias` 拒绝，并先于结构校验在运行时以 `FeedId(4294967294)` 拒绝；精确 id `VIEW_FEED_ID=2147483646` 仅在 `view.enabled=true` 时以 `capture.feeds.id.reserved` 拒绝，`view.enabled=false` 时仍合法（旧行为保留，运行时可注册且不会启用 view）。

## 2. 契约字段与校验（`docs/CONTRACT.md` 由注册表生成，共 98 叶）

`TriggerConfig.view`（全部 `hot`、`read, write`）：

| 字段 | 类型 | 默认 | 校验 | 含义 |
|---|---|---|---|---|
| `view.enabled` | bool | `false` | 布尔；仅模型目标有效 | 是否给本 Trigger 提供 `view` 核心工具 |
| `view.modes` | name[] | `[]`（=全部） | 至多 5 个、不重复；取值 `wide`、`roi`、`flow`、`burst_rgb`、`burst_grid` | 允许的预设 |
| `view.max_fps` | float | `30.0` | 0.1–120 | `range`/`preroll` 的 fps 上限 |
| `view.max_window_ms` | uint | `2000` | 1–10000 | 时间窗跨度、`max_age_ms`、`preroll_ms`、`at_ms` 回溯量的上限（毫秒） |
| `view.max_ttl_ms` | uint | `5000` | 1–60000 | TTL 上限；`ttl_ms` 省略时的默认值 |
| `view.max_ttl_turns` | uint | `2` | 1–8 | 单次预约 `ttl_turns` 可声明的最大值（省略=1） |
| `view.max_pure_rounds` | uint | `2` | 1–8 | 连续纯观察轮上限；沿用原始设计“最多 2 次” |

`capture.feeds[*].id` 的两条保留规则：① 任何配置下都禁止 `4294967294`（0xFFFFFFFE）——它按 `id | CAPTURE_FEED_ID_OFFSET` 映射后与保留的 view Feed 内部 id `0xFFFFFFFE` 相同（`capture.feeds.id.alias`），运行时 `check_config_binding` 同样以 `FeedId(4294967294)` 拒绝，校验与运行时一致；② 仅 `view.enabled=true` 时禁止精确值 `2147483646`（`prompt::VIEW_FEED_ID`，`capture.feeds.id.reserved`）；`view.enabled=false` 时该精确值保留旧合法性。`capture.feeds` 的其余规则不变。

字段均走正式 `contract::validate`、`tg get/set/copy/reincarnate` 增量路径与 `contract_doc` 生成器；`contract_registry` 断言叶子数 98 与顶层 section 含 `view`。

## 3. `view` 核心工具

```json
{
  "mode": "wide | roi | flow | burst_rgb | burst_grid",
  "roi": {"x": 0, "y": 0, "w": 32, "h": 24},
  "window": {"kind": "latest", "count": 1, "max_age_ms": 500},
  "ttl_ms": 1500,
  "ttl_turns": 1
}
```

- 必填：`mode`、`window`（含 `kind`）。`roi`：仅 `mode=roi` 必填，其他模式出现即拒绝；物理像素，`x,y ≥ 0`，`w,h ∈ [1,8192]`，并必须落在已观测视口物理尺寸内。预测/捕获前未观测到视口时 ROI 被拒绝（不猜）。
- 未知字段（包括顶层 `format`、`fps` 放错位置等）一律拒绝；`ttl_ms` / `ttl_turns` 超出配置上限或为 0 拒绝。
- 菜单中的模式受 `view.modes` 限制；运行期请求同样按当前配置快照再校验。`view.enabled=false`、无 `VIEW` 权限、`input.tools.core=false`、非 Functions 协议时看不到工具；即使直接构造调用，`view_intent` 用 `Recipe::offers_view()`（等价于 `request_tools(false)` 里实发目录含 Functions `view`）拒绝并回 `intent.refused{op:"view"}`，不增加尝试计数、不 arm、下一载荷不变（策略不是靠隐藏菜单）。`Recipe::offers_view()` 就是实际发给传输层的目录，因此 `input.tools.core=false`、`view.enabled=false`、缺 VIEW、ring/protocol 不允许、历史前缀缺 schema 或 core allow-list 不含 `view` 都会同步生效；末尾 `input.tools.tail` 只是内核动作目录，不能添加 `view`。
- 路由能力在**接受前**检查：`ModelTransport::capabilities` 返回的 image=false 时直接拒绝（“route … declares no image input capability”）；不会先接受再靠组装失败。
- 参数错误、纯观察超限、能力不支持都用正常工具回执 `{"error":"view rejected: …"}` 并在 `intent.refused{op:"view"}` 审计；被拒调用不武装状态。每轮 `view` 调用尝试至多 4 次（含被拒），超限明确拒绝。

| mode | 固定 `format` | 最少帧 | 允许的 window |
|---|---|---:|---|
| `wide` | `raw`（全视口 JPEG） | 1 | `latest` / `at` / `range` / `preroll` |
| `roi` | `raw`（ROI 物理像素 1:1 JPEG） | 1 | `latest` / `at` / `range` / `preroll` |
| `flow` | `flow`（稀疏光流箭头） | 2 | 仅 `range` / `preroll` + `fps` |
| `burst_rgb` | `rgb`（RGB 三通道时间复用） | 3 | 仅 `range` / `preroll` + `fps` |
| `burst_grid` | `grid`（2×2 残影拼图） | 4 | 仅 `range` / `preroll` + `fps` |

Window 形状：

- `{"kind":"latest","count":1..=8,"max_age_ms":1..=view.max_window_ms}`。
- `{"kind":"at","at_ms": at}`：`-view.max_window_ms ≤ at ≤ 0`（相对下一轮锚点，不能指向未来）。
- `{"kind":"range","range_ms":[a,b],"fps": f}`：`a<b≤0`，`-a≤max_window_ms`，`b-a≤max_window_ms`，`0.1≤f≤view.max_fps`。
- `{"kind":"preroll","preroll_ms": p, "fps": f}`：`1≤p≤max_window_ms`，fps 同上；当前 Trigger 必须有下一 scheduled due（`next_due_us`）。
- `fps` 仅 `range`/`preroll` 必填，其他 window 出现即拒绝。窗口理论位置数 `span_us/step_us + 1` ≤ 64，且对 `flow`/`burst_rgb`/`burst_grid` 必须 ≥ 最少帧数；否则拒绝并写明得到/需要的帧数。
- 预留 `VIEW_FEED_ID` 的 feed 由宿主根据 view 规格固定构建：`scale=device`、`quality=host.device.capture_quality`、`detail=high`、`max_frames=64`、`max_bytes=192MiB`。

## 4. 执行链（复用现有管线）

1. **解析**：`host/parser.rs` 对函数工具名 `view` 把原始参数作为 `IntentKind::View(Value)` 封口；不在解析器里做权限/范围裁决，避免参数越界变成中止整轮的协议错误。Compact/Symbols 不产生该意图。
2. **接受**：`host/view.rs::Host::view_intent` 依次检查：本轮配置快照 `view.enabled`、宿主未紧停、内核 `permits(source, VIEW)`、本轮实际菜单是否提供 `view`（`round.caller_twin.recipe.offers_view()`）、每轮调用上限、连续纯观察上限、路由 image 能力、`parse_view_request`、preroll 的 next_due 条件。菜单未提供时直接以 `view rejected: the tool is not offered to this round (Functions with input.tools.core=true is required; view is a core tool)` 拒绝，且发生在 `view_attempts` 自增之前。成功后生成单调 `token`，写 `Host.views.pending[source] = ArmedView{token, version, scene_generation, armed_at_us, expires_at_us, remaining_turns, spec}`；接受新预约时立即调用 `PreRoll::purge_view`，被替换的旧 token 的预卷/ready 块立即失效，不等下一次 `plan`，因此下一轮即使先 dispatch 也不会取到旧 token 的 prepared block。发 `view.armed` 并回工具结果。
3. **预卷/采样**：`PreRoll::plan` 对每个 live handle 先 `sync_view_tokens`：token 变化时只清掉本 Trigger 的 `VIEW_FEED_ID` 的 slots/specs/submitted/skipped/prepared/ready/live_due（新 `Invalidation::Feed`）；然后把 view 的合成 `FeedSpec{id: VIEW_FEED_ID, roi, window, formats:[mode.format]}` 当成第 N+1 个 capture feed 进入原循环：`preroll_ms+fps` 用原 `BlockKey{trigger,version,deadline,feed}` 预卷并在编码池编码；`latest/at/range` 用原 `plan_live_feed` 按窗口 fps（无 fps 则 100 Hz）持续进时间轴，交付时由 `deliver_live` 取样。`ReadyStore` 隔离键不变（trigger/version/feed_id/frame_generation/geometry/format/quality/scene），view 块不与其他 feed/Trigger 共享。
4. **挂到轮次**：`Host::deliver_prepared` 在每次模型轮开始时调用 `take_view_for_round(source, version, round, now)`：再次校验 version/权限/停发/模式/scene generation/ttl/remaining_turns；有效则 `remaining_turns -= 1`（减到 0 即移除并发 `view.served{remaining_turns:0}` 与 `view.decayed{reason:"turn budget spent", remaining_turns:0}`——衰减快照用扣减后的值，和 served 事件一致），把不可变 `RoundView` 快照存进 `RoundState.view`；无效则移除并发 `view.decayed{reason}`，本轮按默认配方。有 view 时 `feeds = [view.spec.feed]`，**完全跳过配置 `capture.feeds` 的准备/交付**；其余（ready store 命中、宿主线程编码回退、媒体报告 `MediaFeedReport.feed=2147483646`、缺帧事件）完全走原逻辑。
5. **临时 recipe**：`llm::start_at` 在组装前调用 `Host::install_view_recipe(id)`：对 `round.turn.recipe` 的 `Arc` 做 `Arc::make_mut` 副本，`Recipe::replace_capture_feeds_with_view` 去掉所有带 `CAPTURE_FEED_ID_OFFSET` 的 feed 块，在原第一个位置插入 `Feed{id: VIEW_FEED_ID|CAPTURE_FEED_ID_OFFSET}`。槽位绑定 recipe 与其它在途轮次不受影响。
6. **组装（失败关闭）**：`assembly::assemble` 识别 `round.view`：view feed 的 capability 协商强制 reject（`AssemblyError::UnsupportedModality`）；view feed 无 prepared 图/空图/几何或年龄不合格 → `AssemblyError::ViewUnavailable`（不发请求）；`apply_image_budget` 如产生任何 `ImageBudget` 降级 → `ViewUnavailable`；`degrade_suffix` 丢弃任何块 → `ViewUnavailable`；最后核对最终后缀里的临时图片数等于预期。view 图片标 `pinned=true`，不让 capture budget 静默丢弃。其他 `capture.feeds` 块已不在本轮 recipe 中，不会混入。`round.assembled` 事件带 `view` 快照与 `media` 报告。
7. **载荷内来源/时间**：`deliver_prepared` 给每个 view 图追加一条 `Annotation{kind:"view", clickable:false, bbox:None, label:"view observation; ephemeral=true; mode=…; format=…; window=…; source=Tn; round=R; version=…; anchor_us=…; captured_us=…; frame_times_us=[…]; frame_offsets_us=[…]; planned=…; filled=…; complete=…; feed=2147483646"}`。组装器原有的 `annotation_text` 会把该注解作为紧跟在图后的 `input_text` 放进真实 `ModelRequest`，所以“时间/来源/模式/窗口/是否完整”在最终载荷里可核对，不是只写日志。
8. **提交（G-20）**：`assembly::assemble` 同时产出 `commit_suffix`：`view_active` 时只保留 `ephemeral=false` 的 `SuffixPart`（文字、Timing、工具结果等），再追加一条短省略说明；`ModelRound.suffix` 存的是这个提交后缀，故 `llm::commit` 的 `delta` 不含 view 图与其长注解。非 view 轮次 `commit_suffix == suffix`，既有行为不变。`context.follow` 仍按提交后的新检查点重定向前缀；旧节点没有被改写。

## 5. 权限、TTL 与 G-20 安全阀

- **作用域**：所有状态键都是内核 `Handle`（含 slot 与 generation）且绑定 `ArmedView.version` 与 `scene_generation`。工具没有其他 Trigger 的入参；无需、也不会读取其他 Trigger 的配置。其他 Trigger 的请求、recipe、权限、视图都独立（`active_vision.rs` 的两 Trigger 同调度测试验证：B 的 ROI 只进 B 的下一次载荷，A 的下一载荷仍是自己的默认整屏帧；A 禁用 view 时调用被拒）。
- **撤权/换代**：`expire_views` 在每个 `Host::step`、`drive`、场景变化后运行，依次检查紧停、配置版本（`ArmedView.version` 与内核 state/round version）、Trigger 是否仍存在/停发、`view.enabled`、`view.modes`、内核 `permits(VIEW)`、场景 generation、TTL、时钟倒退；失效时移除并写 `view.decayed{reason}`。`take_view_for_round` 在派发时用同一判据二次重验。撤 VIEW 后下一轮没有 VIEW → 内核拒绝帧块 → `AssemblyError::Denied`，不发请求（比回退旧图更强）；同时 `allowed_core_names` 下一轮菜单不再含 `view`。
- **TTL/次数**：`ttl_ms` 从接受时刻算；`expires_at_us = now + ttl_ms·1000`。`ttl_turns` 只在成功挂到实际轮次时扣 1；减到 0 即用完。`view.decayed` 的 reason 枚举：`ttl expired`、`turn budget spent`、`configuration version changed`、`trigger retired or generation changed`、`trigger stopped`、`view disabled`、`view mode no longer allowed`、`view permission revoked`、`scene changed`、`clock went backwards`、`no scheduled next round for the preroll window`、`host estopped`。
- **连续纯观察熔断（Anti-Hesitation）**：`ModelRound.pure_view` 初始 true，只有**真实被接受/派发的非 view 动作或控制**才置 false：内核接受并排队的 Effect（click/fill…，`effect_intent` 的 `Ok(added>0)`）、成功开始的 Call/Signal/Program/Any/Track（`start_call` / `signal` 的接受分支）、成功且非纯续订/只读查询的 `tg` 管理命令（`set/new/copy/pause/resume/stop/delete/extend/reincarnate/grant/revoke` 等；`+`、`Tn+`、`renew`、`list`、`get`、`perms` 不重置）、成功应用的 `edit`、成功发布/撤回/调用的宏（`macro_host` 的成功点）。Text、Wait、End、Renew、Reply、只读 SQL `sql` 查询、**任何被拒 intent**（如 Ring2 `tg list` → `Denied`、不在 `output.actions` 的 click、参数非法/未提供菜单的 view）、以及仅文本/仅生命周期的轮次都不重置。每次通过 enable+权限+offer 门后的 `view` 尝试（含之后因参数无效、每轮上限或纯观察上限被拒的）使 `view_attempts += 1`。提交轮次的 `note_view_outcome`：`pure_view=false` → 清零；`pure_view=true && view_attempts>0` → `pure streak += 1`；`pure_view=true && view_attempts==0`（纯文本/仅拒绝/静默等）→ **保持不变**（abort 不调用）。本轮 `view_intent` 计算 `effective = if pure_view { prior_streak } else { 0 }`；`effective ≥ view.max_pure_rounds` 时拒绝新 view。于是 `view,view,拒绝的 tg list,view`：第 4 轮仍被拒；`view,view,纯文本,view`：第 4 轮仍被拒；`view,view,click 被拒,view` 仍被拒；只有成功的 `click` 等被接受动作（`pure_view=false`）才清零并允许继续 view。默认 `max_pure_rounds=2`（原始 W-P623）。
- **不污染长期上下文**：见 §1/§4(8)；提交分支只留省略说明，不保留临时像素/注解；`round.assembled`、`view.served` 保留完整规格供审计。
- **不持久改源配置**：`Host.views.pending` 是内存状态，紧停 `clear_views` 清空；宿主重启即无。配置的 `capture.feeds`、`view.*`、`input.*` 在本特性路径上从不被写。
- **审计**：`view.armed`（接受：mode/format/roi/window/fps/ttl_ms/ttl_turns/token/version/armed_at_us/expires_at_us/remaining_turns/round）、`view.served`（挂到轮次：同规格 + 剩余次数 + round）、`view.decayed`（原因 + 当时规格）、`round.assembled.view`（本轮实际服务快照）。`frame.*` 对 view Feed 用 `feed=2147483646`。

## 6. 测试与证据

`kernel/tests/active_vision.rs`（19 个用例，全部通过公共 `Host::register` / `Host::step` / `ScriptedTransport` / 自研几何设备，不调用内部状态来伪造结果）：

1. `a_roi_view_reaches_the_next_actual_request_and_never_enters_the_committed_branch`：ROI 32×24@ (40,30)；下一实际 `ModelRequest` 的唯一图 URL 解码为 32×24，像素匹配该 ROI 的合成背景色；紧随图后的注解含 `mode=roi; format=raw; window=latest(count=1,max_age_ms=600); source=Tn; round; captured_us; anchor_us; planned=1; filled=1; complete=true`；设备 capture 请求 `roi=(40,30,32,24), scale=device`；随后一轮恢复整屏默认帧（160×120/颜色 40,40,70）；第三轮历史中完全不含该 view URL，但含省略说明；源配置 `capture.feeds` 未变。
2. `a_flow_view_with_a_preroll_window_delivers_the_encoded_temporal_image_and_its_times`：`flow` + `preroll_ms=300,fps=10`；下一载荷图注含 `format=flow`、图注是 flow 编码器自己生成的 `latest frame with flow arrows of seq=… -> seq=…`（不是 raw 的 `raw copy…`）；`frame_offsets_us` 三个/四个实例各在半帧周期 50ms 容差内对应 −300/−200/−100/0ms；`round.assembled.media` view 报告 `window=preroll_ms, planned=4, filled=4, complete=true, anchor_us=deadline, frame_times_us.len=4`，且设备在 deadline 前实际收到预卷 capture（至少 4 次）、`post_trigger_encodes` 与 ReadyStore 命中可按引擎一致读取。
3. `a_range_window_at_ten_fps_serves_three_instants_and_ttl_turns_two_serves_exactly_two_rounds`：`range=[-200,0],fps=10` 的三帧/三个时刻与半周期容差；`ttl_turns=2` 服务第 2、3 两轮后 `view.decayed{turn budget spent}`，第 4 轮恢复 raw 默认配方；F3 额外断言 `view.served` 两次的 `remaining_turns` 依次为 1、0，且 `view.decayed[turn budget spent].remaining_turns == 0`。
4. `invalid_view_requests_are_explicitly_refused_and_never_arm_or_change_the_next_payload`：13 个无效调用（缺 mode/未知 mode/缺 ROI/ROI 越界/缺 fps/fps 超上限/range 指向未来/TTL 超限/grid 帧数不足/flow 用 latest/非 roi 带 roi/ttl_turns 超限/未知字段）各得 `intent.refused{op:view}`，无 `view.armed`；下一载荷仍只有默认整屏帧且无 view 注记。
5. `a_view_past_its_ttl_decays_to_the_default_recipe_and_the_next_request_proves_it`：`ttl_ms=400` 在周期槽之前过期，`view.decayed{ttl expired}`，下一实际载荷是默认整屏图。
6. `consecutive_pure_view_rounds_are_cut_off_until_the_model_acts`：连续第 1、2 轮纯 view 接受；第 3 轮（携带第 2 轮 ROI 图）的新 view 被 `pure view round limit reached` 拒绝；第 4 轮先 `click` 再 `view` 接受；第 5 轮载荷收到第 4 轮 ROI 图；`view.armed` 计数与 `view.served` 对应。
7. `a_revoked_view_permission_decays_the_reservation_and_stops_the_next_round_before_a_request`：`Kernel::revoke(VIEW)` 后立即 `view.decayed{view permission revoked}`；`allowed_core_names` 不再含 `view`；下一周期无 VIEW 被内核 `Denied`，传输层请求数不增（既不泄旧 view 也不回退旧图）。
8. `view_is_not_offered_or_executable_when_config_disables_it_and_other_triggers_are_untouched`：同调度的 A（disabled）与 B（enabled）；A 菜单无 `view`、A 直接调用被 `view is not enabled…` 拒绝；B 的 ROI view 只出现在 B 的下一请求；下一周期二者各自回到自己的配置配方与默认整屏帧。
9. `ring_two_can_use_the_dedicated_view_tool_only_for_its_own_trigger`：Ring 2 的 Functions 菜单包含 `view` 但不含 `define`；`view` 挂到 Ring 2 自己轮次并只服务其下一次请求。
10. `a_text_only_route_refuses_view_before_arming_it`：文本 only 能力路由调用 `view` 得 `declares no image input capability`，无 `view.armed`。
11. `an_accepted_preroll_view_whose_frames_fail_is_not_replaced_by_the_old_recipe`：接受后让设备 capture 全部失败；下一轮 `round.aborted{reason:…ViewUnavailable…no prepared block…}`，`requests` 数不增，`frame.missing` 报 `feed=2147483646`。
12. `an_accepted_preroll_view_without_device_reported_geometry_fails_closed`：设备不报几何；预卷块无法被有区域要求的轮次消费，下一轮 `ViewUnavailable` 且不发请求。
13. `view_field_defaults_and_bounds_round_trip_through_the_config_contract`：默认值/序列化 round-trip、5 个字段边界与 modes 重复/未知值的校验、精确 id 2147483646 仅在 `view.enabled=true` 时以 `capture.feeds.id.reserved` 冲突、`disabled` 时仍合法；F4 断言 0xFFFFFFFE 在 enabled/disabled 两种配置下都以 `capture.feeds.id.alias` 拒绝且不只报 reserved。
14. `a_configuration_version_change_after_arming_decays_the_view_and_restores_the_default_recipe`：接受后把配置替换为 version 2（改 `view.max_ttl_ms`），旧 version 1 预约在下一步 `view.decayed{configuration version changed}`；下一轮载荷恢复新版本配置的整屏默认帧，无 view 图注且 `view.served` 为空。
15. `a_constructed_view_call_is_refused_when_core_tools_are_disabled`（r2 B1）：`view.enabled=true`、持 VIEW、Functions、tail=`click`，但 `input.tools.core=false`；实际请求 tools 无 `view`，直接构造 `FunctionArgsDone name=view` 被 `intent.refused{op:view}`（reason 含 `not offered` 与 `core`）拒绝，`view.armed==0`、`view.served==0`；下一载荷仍只有配置的默认整屏帧且无 view 注记。
16. `a_refused_management_call_does_not_reset_the_pure_view_fuse`（r2 B2a）：Ring2 `view,view,view + tg list(Denied),view`；前两轮 arm，第三轮 view 纯上限拒绝 + tg list 被 Ring 策略拒绝，第四轮 view 仍被纯上限拒绝，`view.armed` 始终 2。
17. `a_plain_text_round_does_not_reset_the_pure_view_fuse`（r2 B2b）：`view,view,TextDelta-only round,view`；第 4 轮 view 仍被纯上限拒绝，`view.armed==2`。
18. `a_refused_action_does_not_reset_the_pure_view_fuse`（r2 B2 补充）：`view,view,(click 被 output.actions 边界拒绝)+view,view`；被拒 click 不算动作，第 4 轮 view 仍被纯上限拒绝。成功 click 后继续 view 的正例由第 6 项保留。
19. `a_roi_view_at_dpr_two_keeps_physical_pixels_and_requests_the_css_capture_rect`（DPR2 证据）：场景 CSS 视口 160×120、dpr=2.0（物理 320×240）；`view roi` 指定物理像素 (40,30,32×24)，设备实际收到的 capture 请求 `roi` 是 CSS 矩形 (20,15,16×12) 且 `scale=device`（宿主正确做 physical→CSS 换算）；下一载荷的 view 图解码为 32×24、像素 RGB≈(160,100,70)（按物理 ROI 原点 40,30 着色），图注 `mode=roi; format=raw; window=latest… planned=1; filled=1; complete=true`、base 注解 bbox 为图内 0,0 32×24，证明 DPR>1 下 view 输出仍是物理 ROI 像素与几何。测试设备改为忠实按 `request.scale × dpr` 换算设备网格与报告物理 ImageGeometry。

回归（同一工作树、同一 `CARGO_TARGET_DIR`、`--all-features --locked --offline`）：`active_vision` 19/19；`active_vision_review`（私有复核探针，临时复制到工作树运行，未提交）14/14；`contract_doc` 4/4（已重新生成 `docs/CONTRACT.md`）；`contract_registry` 21/21；`contract_delta` 35/35；`contract_compat` 12/12；`contract_manage` 20/20；`contract_perm` 16/16；`host_llm` 94/94；`host_preroll` 36/36（串行；并行负载下 ready-store 时窗用例在该机有既有时序抖动，串行稳定通过）；`host_loop` 30/30；`host_unified` 6/6；`host_tools` 12/12；`tools` 6/6；`harness_contract` 27/27；`request_cache` 23/23；`media_encode` 36/36；`media_sampling` 11/11；`media_ready` 23/23；`media_timeline` 35/35。

## 7. 设计理由与未闭项

- 为什么不做独立 view 调度器：现有 `PreRoll::plan/poll/submit/finish/take/deliver_live` 已完整处理预卷锚点、几何来自设备、时间容差、编码线程池、ready 存储、撤权与场景失效、帧缺失审计。view 只是把另一个 `ContractFeed`（保留 id）送入同一管线并把一个 `RoundView` 快照带入下一轮；这最小化了新失效面，也复用了编码器。
- 为什么不把 view 写进 `capture.feeds` 配置：那会持久修改来源 Trigger，并且模型切镜的“下一次即弃”与配置版本/偏好语义冲突；G-20 明确要求临时尾缀与不污染主线。
- 为什么保留文本/Tool 提交而仅剥离图片：现有上下文模型以完整 `CachePoint` 链提交每轮的 user 后缀与助手输出/工具结果；“整轮不提交”会丢掉动作日志并破坏 tool_call 配对，导致下一轮 provider 历史不一致。剥离临时图与注解、补一条短省略说明，在保持 provider 历史合法的同时保证旧前缀节点字节不变且后续轮不被伪彩/不同坐标系的图片污染。
- 未闭：无显式归档 opt-in（干净 wide 帧要长期保留仍由配置 `capture.feeds` 的常规路径承担）；无 view 专用跨轮提醒/立即下一轮（仍由来源调度器产生下一实际轮）；无 Compact/Symbols 宏动词；无 ROI 全局缩略图；`at_ms` 固定窗口在事件驱动来源上可能因起采晚于回溯点而失败关闭（不补造）；`view` 快照/统计不写入磁盘，重启即忘；无专门的 view token/预算计费（它复用既有触发在途/帧预算/RPM 账本，不另起配额）。DPR2 已有合成设备正式用例（第 19 项）；真实浏览器/adapter 的高 DPR 端到端仍未被本套件覆盖（host_process/真实浏览器不在本工作树环境内）。
