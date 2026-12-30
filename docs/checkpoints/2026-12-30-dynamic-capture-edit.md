# 运行中采集配置热编辑验证（2026-12-30）

## 结论

本检查点通过真实 Host 管理入口的 `tg set` 验证 ROI、四种帧窗口、采样率、格式、JPEG 质量、细节等级与 `capture.budget` 的图像数量、字节数和视觉 token 预算。用例检查编辑生效后送到模型的下一份请求。

Feed 级 `max_bytes`、`max_frames` 已覆盖设为零时的拒绝。正值切换后的裁剪效果仍待验证。

契约依据：`docs/CONTRACT.md` 与 `kernel/src/contract` 注册表把这些字段全部登记为 `drain`（无预算重新准入），每轮发射时捕获 `Arc<TriggerConfig>` 快照；在途轮保留旧快照，编辑在排空后（或没有在途轮时立即）对新轮生效。`capture.feeds[*].id` 的保留值和 ROI/窗口校验由配置校验拒绝。

## 测试与覆盖差异

新增 `kernel/tests/dynamic_capture_edit.rs`，每个用例都使用：

- 正式 `HostConfig::from_json_str` + `HostConfig::resolve` + `Host::register_planned` 注册三个真实 Trigger（T1 管理 Trigger、T2 采集目标、T3 无 `write:capture` 授权）；T1/T3 是 `Ring::System`，`tg` 工具调用由 `ScriptedTransport` 的真实 `ModelRequest` 流触发。
- 编辑路径是真实模型轮的工具调用：`ScriptedTransport` 发送 `FunctionArgsDone { name: "tg", arguments: {cmd: "set T2 {...}"} }`，由 `host/intents.rs::manage` 进入 `Harness::tg` / contract manage / `Host::allow_root` 授权；不直接改配置。
- 真实 `RecordingDevice` 经测试内 `GeometryDevice` 报告捕获几何并返回合成 RGBA 像素；真实预卷、编码池、ReadyStore 失效、请求组装和 `ScriptedTransport` 记录请求全部走生产路径。`GeometryDevice`/`small_scene`/`clip_pixels` 是本地夹具，形状沿用 `kernel/tests/capture_feed_blocks.rs` 的真实设备夹具并补充了捕获请求时间记录；既有文件未改动。
- 断言证据：`ScriptedTransport` 收到的 `ModelRequest` 输入（图像数量、JPEG SOF 尺寸、URL）、`round.assembled` 的 `degraded` 与 `media` 报告（`planned`/`filled`/`frame_offsets_us`，时间戳来自设备回复的捕获时刻）、`TriggerConfigChanged` 版本、`intent.refused`、`frame.dropped`、ReadyStore `Stats`、kernel 状态/版本/配置快照、以及设备 `CaptureRequest.roi` 与发送时刻。

七个用例覆盖以下行为。

1. `combined_capture_edit_changes_the_next_request_and_invalidates_ready_blocks`：空载时一次 `set T2` 同时把 ROI 从全视口 64x48 改为 8,4,32x24、窗口从 `preroll_ms=200,fps=10` 改为 `preroll_ms=300,fps=20`、格式从 `["raw"]` 改为 `["raw","flow"]`、预算 `max_images=2`。
   - 第 1 轮真实请求 1 张 64x48；其 `round.assembled.media` 为 `planned=filled=3`、相邻帧偏移差约 100ms、时间跨度约 200ms。
   - 编辑后版本 2、`TriggerConfigChanged` 含 version=2、`ReadyStore.invalidated` 增长；第 2 轮真实请求 2 张 32x24（无旧 URL），设备收到新 ROI 的 >=7 次捕获请求且发送时间跨度约 300ms；第 2 轮 `media` 为 `planned=filled=7`、相邻帧偏移差 25–90ms（名义 50ms，含宿主步进抖动）、跨度约 300ms；`degraded` 为空。
   - 随后再做一次仅改 fps 的 `tg set`（保持 300ms 窗口，20→10）：版本 3、`TriggerConfigChanged` 含 version=3；第 3 轮请求仍为 2 张 32x24，其 `media` 为 `planned=filled=4`、相邻帧偏移差 50–160ms（名义 100ms）、跨度约 300ms。
   - 请求 payload 本身不携带 fps 或帧数；因此 fps/帧窗生效的可见性落在该轮的 `round.assembled.media` 事件与真实设备捕获请求时间戳上，请求侧可见变化是 ROI 几何、格式导致的图像数与预算。
2. `in_flight_round_keeps_the_old_snapshot_and_the_next_round_uses_the_edit`：T2 第 1 轮由 `ScriptedTransport` 的真实 `Step::Wait(3s)` 保持在途，期间经 T1 的 `tg set` 修改 ROI/窗口。编辑被接受后 kernel 状态为 `Draining`、有效配置仍为版本 1；在途 `ModelRound.version==1` 且其 `config` 快照仍为旧 ROI/格式/`preroll_ms=200`；期间没有启动新轮。排空等待时旧版本 ReadyBlock 被失效（`blocks==0`），旧轮继续持有一轮已取到的 `PreparedBlock`。随后旧轮按其脚本正常收到 `Completed`（目标 Trigger 有 `round.committed`，`round.aborted` 为 0），排空后版本 2、状态 `Running`；下一份真实请求为 48x32 的新 ROI，设备收到对应捕获请求。旧请求内容没有再重复比较（`ScriptedTransport::requests()` 每次返回已记录请求的 clone，比较本身是同义反复），改为断言在途 `ModelRound` 快照与正常完成事件。
3. `illegal_reserved_unauthorized_and_stale_edits_are_refused_atomically`：依次验证 (a) 非法 ROI（`w=0`）被校验拒绝；(b) 保留 Feed id `4294967294` 被拒绝；(c) T3 缺少 `write:capture` 时合法 ROI 编辑被拒（仍产生 T3 自己的模型请求）；(d) 合法 ROI 编辑成功到版本 2；(e) 携带过期 `v:1` 的编辑被拒。每个拒绝后 `kernel.config(T2)` 序列化结果与版本不变，拒绝事件在总线上；之后第 2 轮请求只反映被接受的 ROI 编辑（32x24、1 张 raw），非法/越权/过期补丁均未生效。
4. `budget_tightening_truncates_and_the_zero_lower_bound_is_refused`：初始 `raw+flow` 无预算上限时第 1 轮请求 2 张 64x48；把 `max_images` 收紧为 1 后第 2 轮请求 1 张，`round.assembled.degraded` 报告 `the capture budget dropped 1 oldest unpinned image(s)`；再把 `max_bytes` 收紧为 1 后第 3 轮请求 0 张（保留文本观测），`degraded` 报告 `the capture budget dropped 2 oldest unpinned image(s)`；`max_images=0` 违反契约下界 `>= 1`，整条编辑被拒且版本、预算配置与后续第 4 轮请求（0 张、同样的 2 张丢弃原因）不变。
5. `visual_token_budget_tracks_detail_on_the_next_request` 保持 64×48、200 ms、10 fps 和 3 帧采集窗口。高细节图片的预算从 180 降到 179 个视觉 token 时，下一份请求只保留文本。只将 `detail` 改为 `low` 后，预算仍是 179，图片重新出现。预算为 159 时保留低细节图片，158 时丢弃。测试同时检查新配置版本、实际请求的图片尺寸和 `detail` 字段，以及 `round.assembled` 中的丢弃原因。
6. `window_edits_select_new_frames_and_encode_the_next_request_at_feed_quality` 从预卷切到最近两帧、触发前 160 ms 的单帧、触发前 300 至 100 ms 的三帧区间，再回到预卷。四次编辑的 JPEG 质量依次为 20、100、45、75。每轮先核对实际帧时间与锚点，再按新质量编码时间线中最后一张入选帧，逐字节核对请求里的 JPEG。设备采集质量保持不变。
7. `invalid_window_quality_and_limit_edits_leave_the_capture_unchanged` 验证九次 `Invalid` 拒绝，涵盖多窗口并存、最新帧模式遗留 fps、逆序区间、质量 19 和 101、Feed 帧数和字节上限为零、请求字节和视觉 token 上限为零。每次拒绝后配置和版本都不变，后续三帧预卷仍送出一张 64×48 图像。

与既有覆盖的差异：`kernel/tests/kernel_contract.rs` 在 kernel 层验证 hot/drain 快照与版本；`host_preroll.rs`/`media_ready.rs` 验证真实预卷与 ReadyStore 失效（`host_preroll.rs::a_block_is_sampled_with_the_specification_of_its_version` 通过直接 `replace_config` 和 ReadyBlock 验证窗口版本，不走 `tg`）；`capture_feed_blocks.rs` 验证真实设备到 ModelRequest 的采集块；`host_llm.rs`/`request_cache.rs`/`verify_stream.rs`/`verify_video.rs` 在组装层验证预算丢弃；`change_watch.rs`/`trigger_wiring.rs` 覆盖其它 `tg` 生命周期路径。上述测试都没有把真实的 `tg set` 管理入口、真实预卷/编码/ReadyStore、真实设备 ROI 上报和 `ScriptedTransport` 收到的下一份真实 `ModelRequest` 串成一个采集配置热编辑回归。本文件补上了这条端到端链，并保留在途轮 drain 与批量拒绝原子性的对照；`GeometryDevice` 夹具在集成测试之间无法直接共享，因此采用本地复制并在文档中说明。

## 行为观察与残余风险

- 在途轮已有请求后做 `drain` 编辑，编辑先被挂起（`pending`），Host 接受后在下一次驱动排空配置队列并对旧版本做 ReadyStore 版本失效；已取块的旧轮继续使用自己的 `PreparedBlock`/请求，且不会用新配置再发请求。测试用状态、版本、配置、请求和完成事件固定了这一顺序，但它是实现细节，契约只要求“在途轮保留快照、排空后生效”。
- ReadyStore 的证据是聚合统计：`invalidated` 增长、在途排空阶段 `blocks==0`、恢复后 `blocks>=2`。`ReadyStore::Stats` 不暴露块所属的 trigger/version/format，因此测试与文档都不声称“新版本恰好存有 raw 与 flow 各一块”；新格式生效由下一份请求确有 2 张图像（单 feed 每格式一张）与 version=2/3 事件、配置快照共同证明。
- 请求侧 `ModelRequest` 的输入结构没有 fps 或窗口帧数字段；帧窗/fps 生效通过同轮 `round.assembled.media` 的 `planned`/`filled`/`frame_offsets_us` 和真实设备捕获请求时间戳验证。`media.frame_offsets_us` 是实际选帧时刻相对锚点的偏移，受宿主 1ms 步进与捕获提前量影响，因此测试对相邻间隔使用带抖动的区间（见上），并同时要求 `planned`/`filled` 精确值与约 200/300ms 的总跨度。
- 请求级 `capture.budget.max_bytes` 按图像 URL 字节计费。此处使用未固定的采集图，未构造固定的 view 图像。所有图片都被丢弃时，测试核对降级原因与保留的文本。
- 测试使用注入的 `ManualClock` 和小尺寸合成帧（64x48、32x24、48x32），不启动 Chrome/adapter；真实浏览器像素与设备时钟边界不在本检查点范围。设备泵、编码池和输出收集沿用既有夹具的短 `thread::sleep` 泵；在途轮用例额外使用 3 秒真实 `ScriptedTransport::Wait` 作为可控窗口，并配合有界的 host 步进等待（正常在毫秒级完成编辑，3 秒为慢 CI 留出余量）；这是测试 setup 的真实时间依赖，不是断言阈值，极端繁忙环境仍需关注该窗口。
- 未覆盖多个在途轮并存、连续挂起的多次 drain 编辑、`frame_change`/view 模式、`Plan::Cancel` 回滚，以及 Feed 级帧数和字节预算的正值切换。

## 实跑命令与结果

每个场景都会读取真实请求中的 JPEG 尺寸。该测试目标需要 `browser-host` 提供的编解码器，设备为本地夹具，无需启动浏览器。仅启用所需功能时，在仓库根目录运行以下命令。

```sh
cargo test --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --features browser-host --test dynamic_capture_edit -- --test-threads=1
```

### 原始四项 Windows 校验

环境：Windows；在 `kernel/` 目录运行 cargo 命令，并将 `CARGO_TARGET_DIR` 指向仓库外的独立构建目录（不写入公共文档）。当前提交基于 `origin/main` 合并基 `e63a99fe6e8c8fa876cd2c2fa9d56af35987c184`。

- `cargo test --locked --offline --all-features --manifest-path kernel/Cargo.toml --test dynamic_capture_edit -- --test-threads=1`：修复后连续运行 3 次，均 `4 passed; 0 failed; 0 ignored`，`finished in` 分别为 15.23s、15.50s、15.45s，退出码均 0。
- `cargo check --locked --all-features --all-targets`（在 `kernel` 目录运行）：退出码 0，`Finished dev profile`（仅有既有未使用导入/可变警告，无错误）。
- `cargo check -p hyperreactor-kernel --no-default-features`（在 `kernel` 目录运行）：退出码 0，`Finished dev profile`，1 个既有 `unused_mut` 警告。
- `git diff --check`：无输出，退出码 0。

### Debian x86-64 补充校验

在 Rust 1.101.0 上，原始四项以全功能构建运行，全部通过。关闭默认功能后，四项都因没有 JPEG 而失败，其中一项直接索引了空列表。测试目标现声明需要 `browser-host`，在途请求用例先验证图像数量和尺寸。缺少该功能时，显式选择测试目标会得到 Cargo 的依赖提示。

补齐窗口切换和无效编辑用例后，上面的最小功能命令与全功能命令各通过 7 项，均为 0 失败、0 忽略。测试使用合成像素和本地传输，未调用在线模型。

## 未跑项与原因

- 未运行 `npm test`/`npm run test:browser`：本变更没有修改 Node/browser 代码，且任务要求的 Rust 全套检查在离线环境完成；浏览器真实链路不在本检查点范围。
- 未运行 `--release` 全套测试：本次只新增集成测试，未改运行时路径，聚焦回归与全量编译检查已覆盖。

## 文件与回退

以下两个文件随测试新增。
- `kernel/tests/dynamic_capture_edit.rs`
- `docs/checkpoints/2026-12-30-dynamic-capture-edit.md`

若要移除整个测试，还需一并移除 `kernel/Cargo.toml` 中名为 `dynamic_capture_edit` 的测试目标。此项声明不改变默认功能或运行时配置。
