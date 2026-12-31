# HyperReactor 第二阶段：架构路线图与首批改进清单

状态：执行中（截至 2026-12-31，Asia/Shanghai；§1.1 同步到 `origin/main` `343233c`；§1.2 保留 2026-12-30 22:40 +08 历史快照）

> 本文件是第二阶段的执行路线，不是完成声明。它把“边界清晰、跨平台、可维护、可信任且真实效果可验证”拆成有依赖门控的小步交付。基线数字与安全事实分别见 `docs/architecture/BASELINE.md`（PR #489）、`docs/architecture/TRUST-BOUNDARIES.md`（PR #490）与 `docs/architecture/MODULE-BOUNDARIES.md`（PR #491）；三份文档均已合入主线（详见 §1.1）。

## 0. 原则与边界

- **先精确证据，再改结构**：记录完整 SHA、实际平台/工具链、feature 集与测试层级；既有失败单列，不伪装成新回归或新通过。
- **小步、可逆、单一边界**：每次 PR 只处理一条边界，给出受影响模块、行为是否变化、基线 SHA、测试/性能证据、未验证项与回滚方式；禁止一次搬空 Host 或全仓格式化。
- **兼容优先**：保持公开接口路径、配置格式、计时行为、错误语义、授权与恢复契约；纯移动/纯提取不改变序列化与错误文案。
- **不夸大安全能力**：区分库能力、生产接线、测试实跑与未来目标；不为通过测试放松白名单、拒绝、取消或隔离限制；安全行为变化必须独立复核。
- **证据分层**：合成单测、集成测试、真实 OS/浏览器、真实模型与真实端到端各有证明范围，不能互相替代。
- **不以数量为验收**：PR/测试/功能数量、行数减少或 crate 数量都不是目标；验收看风险是否降低、边界是否清晰、成本是否可测、真实效果是否可复现。
- **离线与授权**：常规验证离线；不调用付费接口、不使用真实秘密、不针对未经授权的外部目标。
- **协作同步**：动工前重抓开放 PR 与近期活跃分支文件占用；不触碰他人文件；先记录/申请产品或安全决策，再改行为。

## 1. 执行状态与证据快照

### 1.1 当前执行状态（截至 `origin/main` `343233cb674d3a145afecb96884d78c3d66c20aa`，2026-12-31 +08）

- **主线基线**：本次核对时 `origin/main` 已推进到 `343233c`（2026-12-31 07:51:56 +08，含 5 份新架构/证据文档 #555/#563/#568/#570/#576 与测试/示例 #603/#604/#605/#608/#610/#611/#612/#613/#614/#616；r11 基线 `306fd53` 含 #609 复杂度门禁生产 scope 与基线修正；其前 `3af6cef` 含 #601 privacy CLI fail-closed 测试、`f41aa89` 含 #607 合成 context-edit 输入导出、`78b258d` 为 r10 文档同步 #606；r10 基线 `478ed3b` 含 #602 high-DPI 边缘捕获视口约束；上一版 `298ed43` 含 #597 预热与重复采样 CPU/内存证据；更早 `9471af9` 含 #593/#594/#552；此前 #588 共享 policy/point 测试 helper `c1bb0c0`、#591 带时间戳 ASR 修订回放 `2c6b267`、#590 有界 stdin voice transcript 数组 `fe811fd`、#589 复杂度棘轮 `581bd07`、#586 外部 slot proposal 顺序/重叠尝试测试 `900f398`、#585 路线图同步 r8 `460325b`、#575 恢复测试 `CutAt` wrapper 共享 `de5b527`）。上一版 §1.1 记录截至 `de5b527`；其后合入 #585（本文件上一轮同步，`460325b`，1 文件 +21/-17 行）、#586（`900f398`，`kernel/examples/review_attempts.rs` 与 `research/harness/README.md`，2 文件 +183/-5 行）、#589（`581bd07`，复杂度棘轮脚本/基线/文档与 17 个 stdlib 测试，4 文件 +1687 行）、#590（`fe811fd`，`docs/VOICE-QUERY-CLI.md`、`kernel/src/voice_query_cli.rs`、`kernel/tests/voice_query_cli.rs`，3 文件 +247/-39 行）、#591（`2c6b267`，`docs/VOICE-QUERY-CLI.md` 与 `research/duplex/replay/` 示例/测试，5 文件 +299 行）、#588（`c1bb0c0`，共享 policy 与 committed-prefix point helper，10 文件 +65/-94、净 -29 行）、#552（`7437f79`，隔离子进程采样进程 CPU/内存并更新 `EVIDENCE-MATRIX.md`/证据 JSON，3 文件 +334/-30 行）、#594（`c0fdc4a`，加固复杂度棘轮阈值配置与基线更新，3 文件 +532/-28 行）、#593（`9471af9`，`test_helpers/security_policy.rs` 复用 policy helper 别名，1 文件 +2/-14 行）。更早的 #565/#567/#569/#571/#573/#575/#577/#579/#580/#583，以及 #502/#549/#548、#561/#557/#566/#534 等以合入记录为准。上一版 §1.1 为 r9 截至 `9471af9`；其后合入 #595（`2a89fcf`，先结算 program 尝试再接纳已发布候选；`review_attempts.rs` 与 `research/harness/README.md`，2 文件 +174/-48）、#592 本文件 r9 同步（`f3e1f86`，1 文件 +19/-19）、#599（`71162ec`，duplex 意图相邻已交付 partial/final 回放；`research/duplex/replay` 3 文件 +108/-4）、#598（`f94b4ad`，内联单测外移，9 文件 +453/-396，最终 6 模块外移）、#596（`5e22d9b`，共享 macro fixtures，3 文件 +87/-129，净 -42）、#600（`300ff27`，共享 scripted fixtures，3 文件 +78/-113，净 -35）、#597（`298ed43`，CPU/内存预热 4 轮 + 3 次独立子进程、每次 12 轮采样共 36 次计量，3 文件 +367/-80）、#602（`478ed3b`，High-DPI 边缘捕获保持在 CSS 视口内，5 文件 +248/-48，含 `host/preroll.rs`/`preroll/geometry.rs`/`scene.rs` production 改动）。历史快照中的“待合入/阻塞”状态不代表当前；各轮同步仅核对合入记录与文件清单，未重跑这些 PR 的测试或示例（r11 门禁复跑结果见复杂度段）。
- **r11 新增已合入测试与示例（#601/#607）**：#601（`3af6cef`，1 文件 +276）在 `kernel/tests/privacy_operator_cli.rs` 增加真实进程 fail-closed 测试矩阵，覆盖未知/重复/缺失参数、未知分类、非正 node/pos、>1024-byte marker、缺失/空 archive 与缺失 node；断言退出码 2、空 stdout、stderr 类型化 JSON、不回显 canary/archive 路径且 archive digest 不变；测试 1→2，PR 记录 `--test-threads=1` 下 2/2 passed（0.88s），未改生产代码。#607（`f41aa89`，2 文件 +114/-8）为 `kernel/examples/compare_context_policies.rs` 与 `research/harness/README.md` 增加 `--input append|summary|selective before|after|repeat`，仅导出固定 32-note 合成夹具中选定请求的 `input` JSON（不含后续请求、policy 标签或答案键），默认/`--repeat` 数值比较保留，非法参数退出 2；PR 记录两个 feature 集合的示例测试各 5 passed、九种选择各两次字节一致、8 个拒绝调用与 21 次独立阅读；不读真实会话、不联网，不声明 provider cache 或 native tool-history。
- **r12 新增已合入测试、fixture 与示例（#603/#604/#605/#608/#610/#611/#612/#613/#614/#616）**：#603 audio formal-request CLI fail-closed（`d71ae5b`，1 文件 +289）、#604 anchor/harness contract fixtures（`b19c973`，3 文件 +67/-85）、#605 audio-file CLI 参数/chunk 边界（`ce5a5f9`，1 文件 +101）、#608 voice-query usage/help（`d4d8b07`，1 文件 +237）、#610 goals CLI usage/envelope（`833c159`，1 文件 +394）、#611 offline duplex replay latest-waiting speech queue（`1fb4abe`，3 文件 +99/-7）、#612 goals invalidation/resume allowlist（`54785d7`，1 文件 +348）、#613 probe/management fixtures（`58c1028`，3 文件 +62/-79）、#614 goals single-object atomic apply/WAL sidecar refusal（`ea67db7`，1 文件 +134）、#616 one-step motion forecast at second Trigger（`4fbc85d`，4 文件 +278/-56，改 examples 与 `docs/TRACKING.md`）；以上均不改变生产库语义（仅测试/示例/文档），本次未重跑这些测试；r11 文档同步 #615 为 `bcbe622`（1 文件 +14/-13）。
- **r12 新增五份架构/证据文档（均为已合入的草案、证据或边界记录；不是已批准决策，也不是已实现能力）**：[API-POLICY.md](API-POLICY.md)（#555，`2884f16`，+108 行；D-03 公开 API 分级/semver/兼容/弃用政策草案，明确“不是已生效承诺”）、[TRANSPORT-CONTRACTS.md](TRANSPORT-CONTRACTS.md)（#563，`b3f2b72`，+146 行；D-05 传输能力/协议契约与离线测试接口草案，明确“不是协议实现优先级”）、[FEATURE-MATRIX.md](FEATURE-MATRIX.md)（#568，`08ccf62`，+126 行；D-02 输入的 feature 组合实测证据，指定提交/平台/命令下结果，不能外推为“受支持”）、[RESEARCH-BOUNDARIES.md](RESEARCH-BOUNDARIES.md)（#570，`9c8ad46`，+89 行；研究/RSI 实验证据分级与记录边界草案，不是新增审批流程/治理规则）、[MODULE-BOUNDARIES.md](MODULE-BOUNDARIES.md) §10（#576，`343233c`，+23 行；`host/model_text.rs` 补审：职责单一、依赖窄、无环，非待提取候选；公开类型分类待 D-03；静态阅读 `4215710` 快照，未运行测试）。
- **文档与治理已合入**：#489 基线（`85683ce`）、#490 信任边界（`0e0c42c`）、#491 巨石审计（`0c9a6ee`）、#492 本路线图（`598439e`）、#515 收敛/PR 粒度/仓库卫生规则（`cf61e67`，写入 `CONTRIBUTING.md` 与 PR 模板）、#500 并行思维研究文档（`569dff8`）。三份分析文档不再处于独立复核或待合入状态。
- **首批与后续边界已合入**：#479 测试移出生产模块（`85c11b7`）、#486 `intents/action_wire.rs`（`8dd7aac`）、#484 重复 late `FrameMissing` 报告去重（`8d95e07`）、#511 parser 操作词汇单一来源（`6ae15ac`）、#542 parser JSON 命令前端子模块（`54264ad`）、#544 视频测试共享 harness（`ad535da`，`verify_video.rs`/`w4_high_fps.rs` 复用 `video_harness/shared.rs`，净 -777 行）、#549 preroll 纯几何与 feed spec helper 提取（`8f98a3a`，`host/preroll.rs` + 新 `host/preroll/geometry.rs`，2 文件 +778/-450）。#484 只做报告去重；preroll geometry 随后由 #549 单独提取。本轮新增已合入边界：#565 native helper 去重（`ff569c3`，`kernel/src/native.rs` +43/-43；`compile_constrained`/`compile_confined` 签名保留，UTF-16 环境项过滤/顺序/最终双 NUL 不变；提交记录 `cargo test --lib native` 10 passed）。
- **本轮其他已合入**：#567 RSI 示例 `never_loop` 与 Clippy 告警清理（`aeeed7f`）、#569 请求模型回执前合并待回执音频（`08e01cd`，`duplex_playback` 示例）、#573 离线 voice CLI 校验已提交最终 transcript（`7a4a5fe`）、#579 有界离线 voice query 配置并覆盖 8 个提交（`3bdaa68`）。
- **本轮质量工具更新（#571/#577/#589/#594/#609）**：#571 修复 `scripts/ci/quality_gate.py` 将 std 宏主 span 归属到不存在的 `kernel/library/...` 伪仓库路径的问题（`4215710`；`scripts/ci/tests` 49 tests OK，旧 45 + 4 新；`host_program.rs|cloned_ref_to_slice_refs` 回到仓库调用点）。#577 显式刷新 Clippy 基线（`cf894fa`）：旧 `685 warnings/267 keys @ Rust 1.96.0 @ 6adc2b3c` 保留为历史，新基线为 `705 warnings/243 keys @ Rust 1.99.0 @ 4215710`；较旧基线 +82 warnings/17 keys 全为 Rust 1.99 工具链在既存行上新触发的 lint（`chunks_exact_to_as_chunks` +78、`needless_late_init` +2、`question_mark` +2），-62 warnings/40 keys 为工具链不再产生的 `nonminimal_bool`（-17/10 keys）与已审阅测试清理（-45/30 keys），净 +20 warnings/-24 keys；`docs/ci/BASELINE.md` §5 记录 `4215710` 上复跑 Clippy gate exit 0 PASS（705/243，increases/decreases 空），本轮交付记录另称当前 main 复跑 gate PASS，本次未重跑。#589 新增 `scripts/ci/complexity_gate.py`、`scripts/ci/complexity-baseline.json`、`docs/ci/COMPLEXITY.md` 与 `scripts/ci/tests/test_complexity_gate.py`（`581bd07`，4 文件 +1687 行）：度量 `kernel/src/**` 生产代码的 `clippy::too_many_lines` 与 `clippy::cognitive_complexity`，当时基线为 clean main `de5b527`/Rust-Cargo 1.99.0 上的 307 warnings/76 keys（旧 `--all-targets` 口径，含重复计数与测试告警；#609 后仅作历史，见下）；按 `(file, lint)` 计数，任一 key 高于基线即失败（即使总数下降），cargo 失败、非法/重复 JSON、未知 lint 与范围内零诊断均 fail-closed；含 17 个测试。该 gate 尚未接入 `gates.json` 或任何 workflow；随后 #594（`c0fdc4a`）加固阈值配置与基线更新（`scripts/ci/complexity_gate.py`、文档与测试，3 文件 +532/-28 行；复杂度单测 17→27，全套 CI 单测 76 tests OK），仍未接入。#598 的 clean revised head `f94b4ad` 上按当时旧口径复跑 complexity gate **PASS 307 warnings / 76 keys**（exit 0；too_many_lines 264、cognitive_complexity 43，decreases 0）；此后 #596/#597/#600 只改 `kernel/tests` 与 docs、不改变 production；#602（`478ed3b`，3 个 `kernel/src` 文件）后续改 production 且未更新旧基线/CI 文档。**随后 #609（`306fd53`）修正复杂度门禁为生产 scope**：旧 `--all-targets` 令 lib/bin 正常构建与 test harness 各编译一次，重复计数每条生产告警，并把内联测试诊断纳入；在 clean base `3af6cef` 上旧命令 1709 warnings（307 条 in-scope）、新 `--lib --bins` 命令 334 warnings（147 条 in-scope）；基线由 307/76 更新为 **147 warnings/73 keys**（too_many_lines 127/58、cognitive_complexity 20/15）。减少 160 条 = 147 条重复生产告警 + 13 条纯内联测试告警（managed/sandbox.rs 6、targets.rs 4、signals.rs 2、host/program.rs 1）；消失的 3 个 key 全为测试 key（signals.rs 两个 lint、targets.rs|cognitive_complexity），无生产 key 丢失、上升或新增。4 文件 +302/-150（`scripts/ci/complexity_gate.py`、`scripts/ci/complexity-baseline.json`、`docs/ci/COMPLEXITY.md`、`scripts/ci/tests/test_complexity_gate.py`），复杂度单测 27→29、全套 CI 单测 78 tests OK（49 + 29）；`measured_sha` 为 `3af6cef`。独立复核自采集分析确认重复计数 147 条、13 条内联测试告警、每条生产告警只计一次、生产 key 无丢失/上升，旧命令基线未掩盖新债务，测试 29/78 passed；本次在最终 main `306fd53` 实跑 gate **PASS 147 warnings/73 keys**（increases/decreases 空），并实跑全套 CI 单测 78 tests OK。生产非测试函数跨文件移动仍会改变 per-file 归属并需显式审阅迁移基线（文档化限制）；测试代码复杂度仍由普通 all-targets Clippy 基线 705 warnings/243 keys 与 fmt 覆盖，不纳入此生产棘轮。该 gate 仍未接入 `gates.json`/workflows（#578 占用 `scripts/ci/README.md`、`docs/ci/BASELINE.md`、`docs/ci/GATES.md`、`scripts/ci/gates.json`、workflows 等 + workflow scope），不得写成已启用门禁。
- **本轮测试 helper 与取消测试（#580/#583/#584/#588/#593）**：#580 将四组重复的 policy/limits/field-path helper 收敛到 `kernel/tests/test_helpers/`（`5ac6f6c`，31 文件 +197/-333，净 -136 行；不新增自动测试目标，测试体/断言不变）；其验证记录中 `verify_resident` 的 3 个 `hr_host_process::x1/x3/x4` 失败（`summary.drained=false`）在 clean main `4215710` 同样复现为 21 passed/3 failed，属既有环境失败、不是本次引入的回归；#583 取消清理测试（`8b32044`，`scoped_desktop` 合成拖拽程序返回前检查取消清理）；#584 已 CLOSED、被 #580 覆盖；#575 将 11 个 per-file `CutMacro`/`CutModel`/`CutProgram` wrapper 收敛为 `support::CutAt`（`de5b527`，12 文件 +87/-293，send/exit-73 窗口与各文件切点不变）。#588（`c1bb0c0`）复用 `test_helpers/policy.rs` 于 content_classes/fix_concurrent_model_rounds_r2/w6_context，并新增 `test_helpers/point.rs` 共享 6 个文件的 committed-prefix helper（capability_revoke/grace_budget/harness_contract/maint_contract_routes_retired/signal_input/stream_turn），仅删除本地 helper 与未用导入（10 文件 +65/-94，净 -29 行）。#593（`9471af9`）让 `test_helpers/security_policy.rs` 复用 policy helper（1 文件 +2/-14 行，security_policy 单源复用）。
- **本轮内联单测外移（#598）**：`f94b4ad` 将 6 个内联 `#[cfg(test)]` 模块从 `host/preroll.rs`（2 个：review_r2_tiny_classification / review_r5_encoder_thread_accounting）、`prompt.rs`（catalog_tests）、`native.rs`（win/boundary_tests、low_label_tests、compiler_path_tests）移到同路径文件模块；最终 9 文件 +453/-396（净 +57，生产文件 -390 行），模块路径/测试名/断言/超时/CFG 不变，元数据仍 216 targets/179 test targets；修订时 `host/preroll/tests.rs`（475 行）与 `prompt/staged_commit_tests.rs`（192 行）因格式化后新增 2 个 `clippy::too_many_lines` key（309 vs 307，113/100 与 119/100）被逐字节恢复内联并删除新文件，基线/allow 未动；修订后 clean head 复跑 complexity gate PASS 307 warnings/76 keys（exit 0），fmt ratchet PASS，`--lib` 395 passed/0 failed/1 ignored 且 396 个测试名一致；未跑 integration、browser、live 层。
- **本轮 E2E CPU/内存证据（#597）**：`298ed43` 将隔离 CPU/内存采样从单样本扩展为 3 次独立子进程 + 每次 4 轮不计入的预热（2 success_action + 2 success_text）+ 12 轮采样（6+6），共 36 次计量/证据文件；`EVIDENCE-MATRIX.md` 与 `phase2-e2e-bench.json` 同步更新（3 文件 +367/-80）；旧字段 `iterations=12` 恢复保留（兼容 #552）、`cpu`/`memory` 取第 1 样本值，并修正 #498 标签（原误写 #488）；新增 `sampling`/`samples`/`summary` 与描述性 min/median/max/mean/variance/stddev；Windows 11 ARM64 debug/all-features 下 3 样本 CPU 总量 `406.25/375.0/390.625 ms`、峰值工作集 `20_987_904/20_860_928/20_967_424 bytes`；非 Windows 仍 `unverified`（无 `/proc` 采样），Windows x64/Linux/更大样本/置信区间、逐 Host 归因与 OS 线程数未测；峰值工作集包含预热高水位与启动基线；仍不接入 `npm test`/CI 执行；本次未重跑。
- **本轮测试 fixture 共享（#596/#600）**：#596 将 `macros.rs`/`macro_steps.rs` 的 5 个同体 helper 收敛到 `test_helpers/macro_fixtures.rs`（`5e22d9b`，3 文件 +87/-129，净 -42；仅测试 helpers，无生产变更）；#600 将 `macro_deps.rs`/`w3_stream.rs` 的 5 个 scripted host builder 收敛到 `test_helpers/scripted_fixtures.rs`（`300ff27`，3 文件 +78/-113，净 -35；仅测试 helpers）；两者均非独立测试 target，不改变测试/断言/调用点。
- **实际基线后合并入（#602）**：`478ed3b`（06:56:36 +08）将 high-DPI 边缘捕获保持在 CSS 视口内经 pre-roll 交付，改 `kernel/src/host/preroll.rs`、`kernel/src/host/preroll/geometry.rs`、`kernel/src/host/scene.rs`、迁移测试文件 `review_r2_tiny_classification_tests.rs` 与 `kernel/tests/capture_feed_blocks.rs`（5 文件 +248/-48）；未改 complexity 基线、CI 脚本或文档；r10 同步时未重跑 complexity 或相关新测试。
- **测试、证据与门禁已合入**：#498 本地确定性 E2E 夹具（`5d4e8a4`：`kernel/tests/phase2_e2e_bench.rs`、`docs/architecture/EVIDENCE-MATRIX.md` 与证据 JSON）；#476 未用警告清理（`466ff84`）；#519/#529/#525 恢复测试族表驱动化与共享 helper（`ee8bdce`/`fb56c34`/`56ae105`）；#536/#551 恢复静态卫生门禁收敛（`98fc874`/`5be09cd`）；#545 分层门禁与质量棘轮（`5fe1e98`：`scripts/ci/run_gate.py`、`quality_gate.py`、`gates.json` 共 6 层 40 步，含 fmt/clippy 棘轮与草稿 workflows）。据 `docs/ci/BASELINE.md`，#545 在本地 Windows 11 x64 上对 `6259a826` 测得 fast-windows 166 passed 与 integration-windows 1,986 passed/1 ignored（0 failed，合计 2,152 passed）；这是该实测树的本地记录，不是 GitHub-hosted 运行或当前 SHA 的通过声明。后续合入：#559 短时运动预测对照新浏览器采集的合成评分夹具（`7ed742f`，`browser/motion-fixture.html` 与 `tracking_algorithms.rs`）、#561 audio CLI 测试共享 harness（`7fcf699`）、#548 恢复场景 builder helper 共享（`1c3b4c9`，52 文件 +203/-1683）、#557 `verify_video` 警告清理（`5f03b3a`）、#566 `review_attempts` 已审阅本地尝试对照示例（`312bc69`，含 `kernel/Cargo.toml` 示例条目）、#534 测试警告/死 helper 清理（`f979c3f`，18 文件 +46/-53）。随后 #552（`7437f79`，3 文件 +334/-30 行）在隔离子进程采样进程 CPU/内存并更新 `EVIDENCE-MATRIX.md` 与证据 JSON；该夹具仍不接入 `npm test`/CI 执行；随后 #597（`298ed43`，3 文件 +367/-80）扩展为预热 4 轮 + 3 次独立子进程、每次 12 轮采样（共 36 次计量）并同步更新 `EVIDENCE-MATRIX.md` 与证据 JSON（Windows 11 ARM64 隔离 3 样本；非 Windows 仍 `unverified`）。
- **当前质量门禁限制**：`.github/workflows/ci.yml` 仍是旧单一 `windows-latest` `core` 作业；`scripts/ci/workflows/` 的 ci/extended/release 以及 #578 的 x64 矩阵草案均为未启用草稿（#578 仍 OPEN/CONFLICTING、未合入；需维护者确认门禁/开销/ruleset，交付记录注明所用 OAuth token 无 `workflow` scope，不为此扩权）。#589/#594/#609 复杂度棘轮已合入脚本、基线与文档及硬化（`581bd07`/`c0fdc4a`/`306fd53`）；#609 将口径改为生产 `--lib --bins` 并更新基线为 147 warnings/73 keys（旧 307/76 仅为 `--all-targets` 重复计数/含测试告警的历史口径），在 `306fd53` 复跑 gate PASS 147/73；其后 #603…#616 与 5 份文档只改测试/示例/文档，未改 `kernel/src`/`scripts/ci`，生产 scope 基线仍 147/73（旧 307/76 仅历史），本次未重跑；但未接入 `scripts/ci/gates.json` 与任何 workflow（#578 占用 `scripts/ci/README.md`、`docs/ci/BASELINE.md`、`docs/ci/GATES.md`、`scripts/ci/gates.json` 等 + workflow scope），仍未启用，不得写成已启用门禁；测试复杂度仍由普通 all-targets Clippy 705/243 与 fmt 覆盖，生产 legacy 跨文件移动仍需审阅迁移基线。据 `docs/ci/GATES.md` 在 2026-12-30T16:08Z 的核对，main 无 ruleset、无 required checks（本次未重新查询 GitHub 设置），不得称已启用阻塞 CI。`docs/ci/BASELINE.md` 的配对测量基线仍固定为旧 `0a0057311aa61c9f1e85b07cab210d910038b96a`（测量树 `6259a826`，merge base `6adc2b3c`；是历史对比数据、不是当前 SHA），Clippy 棘轮基线则已由 #577 刷新为 `4215710`/Rust 1.99.0 的 705 warnings/243 keys（可实跑 PASS；旧 685/267@Rust 1.96 仅为历史）；GitHub-hosted 新工作流、真实 Debian/GitHub-hosted Linux 均未验证，Linux 层仍以 #248 合入为前提（#248 仍 OPEN、未合入；Linux 脚本计数待 owner 刷新），WSL2 上 #248 树在合入后的 `extended-linux` 也未宣称 PASS。
- **在途/未合入（本轮核对，2026-12-31 07:54 +08 前只读 API）**：#248 仍 OPEN（Linux portability + CI draft；Linux 脚本计数待 owner 刷新；未合入）；#578（x64 共享契约门禁与 Windows/Linux 矩阵草稿）仍 OPEN/CONFLICTING（API `mergeable_state=dirty`）、未合入；#584 与 #587 均已 CLOSED（未合入，分别被 #580 覆盖/与 #588 重叠后作者关闭）；r10 已合入 #592/#593/#595/#596/#597/#598/#599/#600 与 #602（`478ed3b`）及更早 #588/#589/#590/#591/#552/#594；r11 已合入 #601（`3af6cef`）、#606 文档同步、#607（`f41aa89`）、#609（`306fd53`）；本轮已合入测试/fixture/示例 #603/#604/#605/#608/#610/#611/#612/#613/#614/#615/#616 与 5 份文档 #555/#563/#568/#570/#576；仍 OPEN：#574（model text receipt 边界测试）、#581（redaction/host list/scheme 边界测试）、#582（raw JSONL 敏感负载刻画）、#617（sql following source vacancy/generation rebase 测试）、#618（audio-request RPM admission refusal between chunks）、#562（operator header bounds/post-timeout authoritative reply 测试）等（#574/#581/#582/#617/#618/#562 已由只读 API 确认 OPEN；完整 open 列表因 API 限流未全量重抓）；#397/#201/#196 仍 OPEN。上述未合入项不得写成已合入或已启用。
- **后续观察**：生产顶层同体函数仅余 3 组（其中 2 组被在途 PR 占用），可作后续收敛候选观察，不在本轮动作项内；不据此宣称完成。
- **恢复测试族**：archive-conflict commit 的 25 个组合场景已收敛到单一表驱动矩阵 `kernel/tests/recovery_process/combined_conflict_commit_matrix.rs`，共享 helper 与静态卫生门禁在现有 `recovery_process` 目标内运行（#519/#529/#525/#536/#551）；随后 #548（`1c3b4c9`）将恢复场景 builder helper 收敛到共享 support（52 文件 +203/-1683）；本次同步未重跑该测试族，不新增通过结论或测试计数声明。
- **仍未决/未验证**：D-01–D-05 均未形成决策（见 §7 与 Issue #493）；五份新文档 #555/#563/#568/#570/#576 已合入，但均为草案/证据/边界记录，不是已批准决策或已实现能力；D-01–D-05 仍未决。历史快照中的安全/产品边界不因本同步改变；未新增脱敏/来源分类生产接线证据，不把 `docs/SECURITY.md` 的目标写成已接线。真实 AppContainer 正向验收、真实 Chrome、Windows x64 隔离/FFI 验收、真实模型/供应商与扩展平台矩阵仍未验收；CPU/内存由 #552 + #597 在 Windows 11 ARM64 隔离子进程上测得 3 个 debug 样本（每样本 4 轮不计入预热 + 12 轮采样，共 36 次计量；仅描述性 min/median/max/mean/variance/stddev，非置信区间/显著性检验；峰值工作集含预热与启动基线，非逐 Host 归因；非 Windows 仍 `unverified`，Windows x64/Linux 未测）；Debian x86-64 仍待 Astra（Issue #481），Windows x64 仅有 #545 的本地分层测试记录与 #577 的 Rust 1.99 Clippy 复测记录，不能推断为 OS 隔离或跨平台证据。本次只修改本文件，未改生产/测试代码、CI 脚本、其他文档或 GitHub。

### 1.2 历史证据快照（截至 2026-12-30 22:40 +08；保留当时原文，不代表当前主线）

- **固定架构基线**：`42158a9acd06fde15db050d1594824922a991d4d`（#478，22:15 +08）。交付期间主线已推进到 `e64a8c7`（#483）；基线文档记录的是 42158a9，不追新。威胁模型与巨石审计的代码分析基线为 `1cdec06b876570e4f2e3e31ef3594b4859ad9a7b`，漂移与行号位移已在各自文档标注。
- **规模面**：`kernel/src` 159 个 `.rs` / 160,635 原始行，其中非测试 147,077 行；`kernel/tests` 297 文件 / 226,401 行；45 个 `pub mod`、2,445 个 `pub fn`、0 条 `pub use` 聚合入口；168 个集成测试目标。
- **构建面（Windows 11 ARM64，单次样本）**：clean `--all-features --all-targets` check 64.2s；touch `lib.rs` incremental 12.2s；no-op 0.61s；target dir 5,080.2 MiB。未测完整 all-targets 测试链接、release、Linux/Debian x86-64（待 Astra，Issue #481）与 Windows x64。
- **CI 覆盖盲区**：仅 `windows-latest`；`npm test` + CI 单独测试并集只覆盖 34/168 集成目标（20.2%），134 个只编译不运行；45 处 `#[ignore]`；5 个浏览器 JS 测试未接入 npm/CI；无 clippy/fmt/rustdoc/覆盖率门槛；只跑 `--all-features`。
- **既有 feature 失败（非新回归）**：`--no-default-features --all-targets`、sqlite-only all-targets、ureq-only all-targets 因集成测试假设缺失 feature 而失败；仅 no-default `--lib` 与 browser-host-only all-targets 实跑通过。`docs/CONFIG.md` 与 `docs/TESTING.md` 对 no-default 支持互相矛盾，需要决策 D-02。
- **安全事实**：`classify_origin` 与 `EffectRequest/Element/SceneState::redacted` 在生产 host 路径无调用点；JSONL 与面板 `raw=1` 不过模式脱敏；AppContainer 仅用于已审阅 Trusted 源码，启动前 OS facts 终检存在，Untrusted 始终拒绝，真实 AppContainer 正向验收与 x64 矩阵未完成；审计 journal 哈希链未加密钥。`docs/SECURITY.md` 的相关表述属于目标，不得当作已接线不变量。
- **结构事实**：12 个热点文件（基线 1cdec06）共 50,178 行；`host/mod.rs` 8,663 行 / 88 字段，同时承载调度、语音网关、设备泵、候选源与归档入口；`host/testing.rs` 5,457 行**无 `#[cfg(test)]` 门控**，其中 `pub mod perf` 4,707 行进入默认库，且生产 CLI（`audio_request_cli.rs`、`voice_query_cli.rs`、`bin/hr-host.rs`）直接使用 `RecordingDevice`，不能整体门控。
- **已落地的首批可逆改进**：PR #479（`audit_index` 297 行测试移出生产模块，CI SUCCESS/CLEAN）与 PR #486（`host/intents.rs` 302 行纯 action-wire 映射抽到子模块，保持 `host::intents::effect_of_action` 导出，CI SUCCESS/CLEAN）。两者独立复核均 PASS；CI SUCCESS/CLEAN；待维护者/贡献者合入。
- **占用快照（22:40 +08，仅列与第二阶段候选相关的主要热点文件，非全量）**：`host/mod.rs` 被 #397/#201/#196；`host/testing.rs` 被 #248；`history.rs` 被 #452/#444；`host/config.rs` 被 #417/#267；`host/preroll.rs` 被 #484；`host/assembly.rs` 被 #457；`host/llm.rs` 被 #297；`host/device_bridge.rs` 与 `host/triggers.rs` 被 #276；`host/macro_host.rs` 被 #196；`kernel/src/harness.rs` 被 #477（同时改 `operator.rs`）；`host/intents.rs` 被 #486（新增 `host/intents/action_wire.rs`）；`operator.rs` 还被 #485 修改。占用变化很快，动工前必须重新查询，不能把本快照当保证。

## 2. 技术债分级与依赖

分级：**P0** 安全边界/可信声明；**P1** 结构巨石与证据平台；**P2** 接口演进与长期维护。成本为相对估算（S/M/L），不是工期承诺。

| 编号 | 等级 | 问题 | 影响 | 修复成本 | 依赖/门控 | 下一动作与验收 |
|---|---|---|---|---|---|---|
| P0-1 | P0 | 脱敏/来源分类声明超过生产接线：`classify_origin`、`.redacted()` 未接线；JSONL 与 panel `raw=1` 无模式脱敏 | 隐私与信任声明失真；敏感文本可能进入日志/面板 | M–L | 产品/安全决策 D-01；安全行为改动需独立复核 | 先以威胁模型 C/G checklist 记录；决定后单独 PR 接线或收紧声明，补敏感 canary 正反测试与拒绝/取消回归；不得静默改变 `raw=1`/JSONL 兼容语义 |
| P0-2 | P0 | AppContainer 真实正向验收、Windows x64 矩阵与 FFI 对齐/句柄生命周期未证明 | 无法证明可信程序隔离在真实 OS 上成立；升级/架构差异风险 | M | 受控测试环境、Windows x64 资源；不得放松 Untrusted 拒绝 | 按 TRUST-BOUNDARIES §5/§6 逐项销账：真实 AppContainer 正例、失败不降级、OS facts 终检、FFI 对齐与 Drop 释放测试；明确 TrustedLowIntegrity 不是同用户隔离 |
| P0-3 | P0 | 审计 journal/checkpoint/archive 完整性为未加密钥哈希，可被同用户有写权限者重算 | 同用户威胁模型理解偏差 | S（文档边界）/M（若改密钥机制） | 安全决策；不改变既有格式前先记录 | 在安全契约中明确边界与残余；若要加 HMAC/密钥管理，需独立 ADR、迁移与回滚方案 |
| P1-1 | P1 | `host/testing.rs`（5,457 行）与 `perf`（4,707 行）进入默认生产构建；CLI 依赖 `RecordingDevice` | 编译/审查成本、测试代码与生产类型混合、公开面污染 | M | #248 仍 OPEN（Linux 脚本计数待 owner 刷新；未合入）；纯移动可独立；feature 门控需 D-02 决策 | 先做纯移动 `testing/perf.rs` 保持所有路径（等 #248 合入后立即执行）；再单独设计 `perf` 门控与 CLI RecordingDevice 去留，禁止把 RecordingDevice 一并门控导致生产 CLI 失效 |
| P1-2 | P1 | `host/mod.rs` 巨石（8,663 行/88 字段）：调度、语音控制面、设备泵、候选源、归档入口混合 | 单写者高冲突、难独立测试、修改联动 | L | 被 #397/#201/#196；#482 已新增 `host/model_text.rs`；[MODULE-BOUNDARIES.md](MODULE-BOUNDARIES.md) §10（#576 补审）判定该文件职责单一、无环、非待提取候选，公开类型分类待 D-03 | 先等占用清零，再单 PR 抽 `DevicePump`（约 184 行，保持线程名/锁顺序/Drop 顺序，跑 `pump_order_stress`/`host_loop`/`host_bridge`/`change_watch`）；Voice 控制面先写 TTL/回执/Drop 顺序设计，再分批移类型与方法 |
| P1-3 | P1 | 其他大文件边界未拆：`history.rs` row codec；`config.rs` 解析/校验；`assembly.rs`/`llm.rs`/`device_bridge.rs`/`harness.rs`/`triggers.rs` | 单文件复杂度、审查/回归成本 | S–M 每个边界 | preroll：#549 已合入（`8f98a3a`，纯几何与 feed spec 提取）；本次同步时开放 PR 快照：history #452、config #417/#267、llm #297、assembly #554、harness #527、device_bridge/triggers #276（#444/#457/#477 已合入；占用变动快，动工前须重抓） | 每次只抽一个纯计算/协议边界，保留模块路径与错误/计时语义；preroll 已完成提取，其余边界须先确认占用为零；禁止一次搬空 |
| P1-4 | P1 | CI/feature 覆盖与平台盲区：旧 CI 仅 Windows、旧基线 34/168 集成目标；#545 已落地本地分层门禁与 fmt/clippy 棘轮但未启用为 GitHub 阻塞门禁；#589/#594/#609 复杂度棘轮已合入脚本/基线；#609 改为生产 scope 并将基线更新为 147/73，在 `306fd53` 复跑 PASS 147/73；其后仅测试/示例/文档变更，未改 production/CI，基线仍 147/73（旧 307/76 仅历史重复计数说明），但未接入 gates.json/workflows，本次未重跑；feature 组合 3 个失败、文档支持矩阵矛盾 | 回归漏检、跨平台不可信、支持边界不清 | S–M（工程/CI 配置）；feature 测试修复为中 | D-02 支持矩阵决策（[FEATURE-MATRIX.md](FEATURE-MATRIX.md)，#568，实测证据非支持承诺）；CI 改动需与维护者协调；#248 仍 OPEN 未合入；Astra 提供 Linux；#578 占用相关 CI 文件 | 用已落地的本地分层 runner/棘轮（#545）先量化平台无关契约与 feature 矩阵清单，并修/门控错误的 feature 测试假设；与 Astra 协作 Debian x86-64 构建/测试数据（#481）；#248 合入前不启用 Linux job，草稿 workflows、complexity gate 与本地工具不当作已启用阻塞 CI；只把“实际支持”写进文档与门禁 |
| P1-5 | P1 | 端到端与性能证据仍不完整：#498 已提供本地确定性 E2E 夹具（成功/拒绝/失败、虚拟延迟、token、恢复、取消），但真实 Chrome/provider/AppContainer 未在常规流程，CPU/内存在 Windows 11 ARM64 有 #552 + #597 的隔离子进程 3 样本（每样本 4 轮预热 + 12 轮采样，共 36 次计量，debug profile；仅描述性离散度，无逐 Host 归因；非 Windows / Windows x64 / Linux 未测），夹具未接入 `npm test`/CI 执行 | “真实效果可验证”仍不能由单目标或真实环境缺失的证据成立；优化可能只改善单项测试 | M–L | 自有隔离夹具、确定性模型；不调用付费接口/真实账号；夹具执行接入/扩展指标需单独 PR | 以 #498 夹具为起点（见 §5、`docs/architecture/EVIDENCE-MATRIX.md`），明确其为本地契约夹具而非真实 E2E；再扩展更大样本/置信区间、Linux/Windows x64 与逐 Host 归因及真实设备/供应商层（另列授权/隔离前提）；按 SHA/环境/feature 分列证据；不把单测/compile-only 当端到端证据 |
| P2-1 | P2 | 公开面大（2,445 pub fn）且无稳定/实验/内部边界与 API 兼容政策 | 下游依赖任意内部项、破坏性升级不可控 | S–M（文档/可见性/策略） | 决策 D-03；不能在本阶段直接大改可见性；[API-POLICY.md](API-POLICY.md) 草案（#555，+108）仅为讨论输入，不是已生效承诺 | 以 BASELINE §4 初判为输入，并参考 [API-POLICY.md](API-POLICY.md) 的草案分级/迁移/弃用建议；正式政策仍需 D-03 明确，生效前不得据此改变公开可见性/签名/serde 形状/错误文案/默认值/feature 门控或持久化行为；只对明确内部且无外部调用的项做渐进 `pub(crate)`/feature 边界，每个 PR 单独评审 |
| P2-2 | P2 | 传输层供应商特例 vs 能力/协议契约未定；Responses、Chat Completions、Messages 尚未形成共享能力/协议契约与一致性测试（在途 PR #267/#417 涉及 transport/config，设计时需核对） | 新增供应商重复逻辑、无法共享契约测试 | M–L | 设计先行；与真实网络验证分离；[TRANSPORT-CONTRACTS.md](TRANSPORT-CONTRACTS.md) 草案（#563，+146）为 D-05 讨论输入，不是协议实现优先级或已实现能力 | 参考 [TRANSPORT-CONTRACTS.md](TRANSPORT-CONTRACTS.md) 的能力/协议契约与离线测试接口草案，先做共享一致性测试（SSE/帧上限、取消、超时、错误脱敏、不重试/保守失败）；再评估各协议适配（D-05 未决）；离线夹具测试，真实端到端另列额外前提 |
| P2-3 | P2 | RSI/研究方向未区分已验证/未证明与预算/人工审查边界 | 研究输出可能被误当产品质量或安全证明 | S（边界文档） | 独立实验仓/隔离夹具；人工审查；[RESEARCH-BOUNDARIES.md](RESEARCH-BOUNDARIES.md) 草案（#570，+89）为讨论输入，不是新增审批流程/治理规则 | 参考 [RESEARCH-BOUNDARIES.md](RESEARCH-BOUNDARIES.md) 的证据分级与记录边界：研究实验不替代产品质量指标；每个实验记录预算、种子、环境、失败与人工审查；禁止联网付费/未经授权目标 |
| P2-4 | P2 | 文档漂移：CONFIG/TESTING feature 矛盾、ARCHITECTURE 早期约定、生成契约与大型文档 | 使用者按错误支持边界操作；审查依据失真 | S 每个修正 | 部分文档被开放 PR 占用；需等空档或协调 | 只做证据充分的修正（如 #460 模式），不批量重写/格式化；BigDoc 增长用生成校验与章节所有权控制 |

## 3. 分阶段执行计划（依赖门控）

### 阶段 A：基线、威胁模型与首个可逆边界（文档与首批重构已合入；D-01–D-05 仍开放）
- 三份分析文档及独立复核（#489/#490/#491）已合入主线（`85683ce`/`0e0c42c`/`0c9a6ee`）；不再等待复核或合入。
- 首批重构 #479 测试代码隔离与 #486 `intents/action_wire.rs` 纯计算提取均已合入（`85c11b7`/`8dd7aac`），历史 CI/复核证据保留在 §4。
- 独立复核报告（`REVIEW-phase2-*.md`）只记录仓库外；任何 FAIL 项修复后重跑对应验证（历史记录仍有效）。
- 退出条件：三份文档无事实/隐私/链接阻塞项；首批重构无行为变化且有独立复核结论；产品/安全决策项已明确记录。前两项已达成，D-01–D-05 仍未决（§7），故阶段 A 的产品/安全决策项尚未退出。

### 阶段 B：低风险边界提取（按占用释放逐个执行）
已完成的首批之后边界：#511 parser 操作词汇单一来源、#542 parser JSON 命令前端子模块、#544 视频测试共享 harness（净 -777 行）、#549 preroll 纯几何与 feed spec 提取（`8f98a3a`）；均不在首批表内，细节见 §1.1。
1. **候选 B — preroll geometry（已完成）**：#549 已合入（`8f98a3a`，`host/preroll.rs` 抽取纯几何/键/feed spec helper 到 `host/preroll/geometry.rs`，2 文件 +778/-450），父模块路径与 `PreRoll` 状态保留；如仍需补充 DPR/边界/未知编码表测试，另开单一边界 PR，不再重复提取。
2. **testing/perf 纯移动**：#248 仍 OPEN（Linux portability + CI draft；Linux 脚本计数待 owner 刷新），未合入（`docs/ci/README.md` 仍将其列为 Linux 作业前置）；合入后把 `pub mod perf` 移到 `host/testing/perf.rs`，所有 pub 路径与行为不变；跑 `perf_host`、`perf_host_path`、`bench_host`、`scoped_desktop`、`host_loop` 等；随后另开设计 PR 处理 `perf` 门控与 CLI RecordingDevice（先决策 D-02，禁止一并门控生产路径）。
3. **host/mod DevicePump**：#397/#201/#196 仍 OPEN（未合入；本轮核对），仍待占用清零（动工前重抓）；抽出 L555–738 约 184 行到 `host/device_pump.rs`，保持 `host::DevicePump` 路径、线程名 `hr-device-pump`、锁顺序（poll_lock→queue）、`kick` 空闲等待、`Drop` 顺序与线程 join；跑 `pump_order_stress`、`host_loop`、`host_bridge`、`change_watch`、`host_recovery`。
4. **Voice 控制面设计先行**：在 #397 TTL/有效性变更合入后（#397 仍 OPEN，未合入），写 `voice_control` 边界设计（回执 drop=未确认、容量与 Stop 绕过、邮箱满、poison 恢复、字段 Drop 顺序、锁顺序）；先只移类型/句柄（约 150–200 行或更小），Host 方法分批 PR，禁止与行为变更混合。
5. **history/config/assembly/llm/device_bridge/harness/triggers**：仅在对应占用 PR 合并、且同一 PR 只抽一个无环纯边界时进入；每次重抓占用与 `main`，以符号而非旧行号定位。`host/model_text.rs` 已由 [MODULE-BOUNDARIES.md](MODULE-BOUNDARIES.md) §10 补审（#576）：职责单一、无环、非待提取候选，不启动拆分；公开类型分类待 D-03。

### 阶段 C：可复现多平台证据与工程可信度
- **平台分开记录**：Windows 11 ARM64（#489/#490/#498 的构建/feature/E2E 证据与 #552/#597 的隔离子进程 CPU/内存采样，3 样本/36 次计量）、Windows 11 x64（#545 记录的本地分层门禁测量 `6259a826`，非 GitHub-hosted）、Debian x86-64（仍待 Astra，Issue #481 请求模板已给）、Windows 其他架构/macOS/Linux 其他（未测）。每份证据写精确 SHA、OS/CPU/内存、rustc/cargo/LLVM 版本、feature 集、命令与退出码；不合并或推断未测平台。
- **CI 覆盖**：本地分层门禁与 fmt/clippy 棘轮已由 #545 落地，Clippy 基线由 #577 刷新为 705/243（Rust 1.99.0，可实跑 PASS），#571 修复 span 归属；但 #589/#594/#609 复杂度棘轮已合入脚本、基线与硬化（#609 将生产 scope 基线更新为 147/73，在 `306fd53` 复跑 PASS 147/73；其后仅测试/示例/文档变更，未改 production/CI，基线仍 147/73（旧 307/76 仅历史重复计数说明），本次未重跑），仍未接入 `gates.json`/workflows（#578 占用 + workflow scope，未启用）；#578 x64 CI 草案 OPEN/CONFLICTING 未合入，GitHub Actions 仍是旧 Windows `core`，草稿 workflows 未启用、无 required checks（见 §1.1）；不得把草稿或本地工具当已启用阻塞 CI。下一步先补设计、不放宽门禁：feature 矩阵清单（参考 [FEATURE-MATRIX.md](FEATURE-MATRIX.md) 的 D-02 实测证据，#568，非支持承诺）、测试对 feature 的假设修复、与 Astra 对接 Linux（#248 仍 OPEN、未合入，合入前不启用 Linux job）；任何既有失败真实标注（含 #580 已记录的 `verify_resident` 3 个 `hr_host_process` 环境失败，在 clean main 同现，不得算作新回归）。
- **Windows 构建/性能基线复测**：重构后按同一环境、单次命令与缓存状态复测 clean/incremental/no-op 与 target 体积，比较时说明方差与缓存；不以性能退步换重构收益。
- **端到端基准**：见 §5；#498 已交付本地确定性夹具（任务成功率、失败恢复、取消/资源回收、虚拟延迟、token 成本）；#552 增补 Windows 11 ARM64 隔离子进程 CPU/内存采样，随后 #597 扩展为每样本 4 轮预热 + 3 次独立子进程、每次 12 轮采样（共 36 次计量，debug 描述性统计；非 Windows 仍 `unverified`，Windows x64/Linux、逐 Host 归因与置信区间未测）；夹具尚未接入 `npm test`/CI 执行，真实设备/供应商证据仍需额外前提。
- **安全证据**：按威胁模型 C/G checklist 销账；先测试与文档、再行为变更；真实 AppContainer/Chrome/真实模型验证单独列出前提与授权。

### 阶段 D：接口演进与 RSI 边界
- 基于 BASELINE §4 与真实调用方清单，并参考 [API-POLICY.md](API-POLICY.md)（#555，+108，草案待 D-03）的稳定/实验/内部 API 分类与兼容/版本迁移/弃用建议；正式政策仍需 D-03 明确，新增公共 API 需标明稳定级别与测试。
- 传输层以 [TRANSPORT-CONTRACTS.md](TRANSPORT-CONTRACTS.md)（#563，+146，草案待 D-05；不是实现优先级）为输入，先定义能力/协议契约与共享一致性测试（取消、超时、SSE 上限、错误脱敏、保守失败），再评估 Responses/Chat Completions/Messages 适配，不堆供应商特例；D-05 未决前不新增真实网络/付费调用。
- RSI 研究边界独立记录：当前已验证什么、尚未证明什么、预算与人工审查要求；参考 [RESEARCH-BOUNDARIES.md](RESEARCH-BOUNDARIES.md)（#570，+89，草案，非新增审批流程）但需保持可逆；不替代产品质量指标，不调用付费接口。

### 阶段 E：何时评估 Cargo workspace 多 crate
只有全部满足才评审（不按时间）：(1) 若干纯边界落地并经发布周期无行为回退；(2) 拟拆边界源码无环（不含 Host、harness/history/triggers、llm/intents 闭包）；(3) API/配置/落盘/事件名冻结且有外部消费者清单；(4) 测试钩子已从生产 API 分离；(5) CI 可可靠运行拆分后的全部测试与示例。即使满足，也先试唯一纯计算小 crate，不先拆 Host/history/triggers/harness。

## 4. 首批低风险 PR 清单

| 顺序 | PR/分支 | 内容 | 基线 SHA | 行为变化 | 验证证据 | 回滚 | 状态 |
|---|---|---|---|---|---|---|---|
| 1 | #479 `refactor/audit-index-tests` | `audit_index.rs` 内联 297 行单测移出到 `audit_index/tests.rs` | 1cdec06 | 无（仅测试分离） | `audit_index` 7/7；`--lib` 383 passed/1 ignored；CI SUCCESS/CLEAN | revert 单提交 | 已完成：已合入（`85c11b7`）；历史独立复核 PASS/CI 证据保留 |
| 2 | #486 `refactor/intents-action-wire` | `intents.rs` 302 行 action-wire/lifecycle 纯映射抽到 `intents/action_wire.rs`，保留 `effect_of_action` 路径 | 42158a9 | 无（纯移动，公开路径不变） | `host::intents` 5/5；`--lib` 383 passed/1 ignored；`host_bridge` 36/36；all-targets 与 no-default lib check exit 0；CI SUCCESS/CLEAN | revert 单提交 | 已完成：已合入（`8dd7aac`）；历史独立复核 PASS/CI 证据保留 |
| 3 | #489 `docs/phase2-baseline` | 基线 + 可复算脚本（已清理本地路径） | 42158a9 | 无 | 静态数字由脚本生成；Windows 实测；独立复核 PASS（2bb038a）；8fbf863 采纳非阻断小修，CI 运行中 | 删除新增文件 | 已完成：已合入（`85683ce`）；历史复核/CI 记录保留 |
| 4 | #490 `docs/phase2-threat-model` | 信任边界/威胁模型与 ADR-0001；明确未接线与未验证项 | 1cdec06（注明漂移） | 无 | 实跑清单/未跑清单分列；独立复核 PASS（5f9d0c8）；CI SUCCESS/CLEAN | 删除新增文件 | 已完成：已合入（`0e0c42c`）；历史复核/CI 记录保留 |
| 5 | #491 `docs/phase2-module-boundaries` | 五大巨石与相关文件边界审计及候选 | 1cdec06（父 e64a8c7） | 无 | 静态扫描+占用快照；独立复核 PASS（6ca5228）；1cef580 非阻断措辞，CI SUCCESS/CLEAN | 删除新增文件 | 已完成：已合入（`0c9a6ee`）；历史复核/CI 记录保留 |
| 6 | 条件执行（已完成） | preroll geometry 纯计算提取（候选 B，由 #549 落地） | — | 无（保留全部 pub 路径/计时语义） | `8f98a3a`：`host/preroll.rs` + 新 `host/preroll/geometry.rs`，2 文件 +778/-450；其余边界用例按需另开 PR | revert 单提交 | 已完成：已合入（`8f98a3a`） |
| 7 | 条件执行 | testing/perf 纯移动到 `host/testing/perf.rs` | 届时最新 main | 无（路径/行为不变） | 等 #248 合入；perf_host/perf_host_path/bench_host/scoped_desktop/host_loop | revert 单提交 | 仍阻塞 #248（OPEN；Linux 脚本计数待 owner 刷新；未合入；`docs/ci/README.md` 列为 Linux 前置） |
| 8 | 条件执行 | host/mod DevicePump 提取 | 届时最新 main | 无（线程/锁/Drop 顺序不变） | 等 #397/#201/#196 合入；pump_order_stress/host_loop/host_bridge/change_watch | revert 单提交 | 仍待占用清空（#397/#201/#196 仍 OPEN、未合入；动工前重抓） |
| 9 | 需决策后 | 脱敏/来源分类接线或声明修正 | 届时最新 main | 是（若接线，安全行为变化） | 独立安全复核 + 敏感 canary/拒绝/取消回归 | 设计回滚路径后单 PR | 仍等 D-01（未决） |

首批之后已合入的后续项（不在上表范围内）：#484 late `FrameMissing` 报告去重、#498 本地确定性 E2E 夹具、#500 并行思维研究文档、#502 合成多轮 RSI 示例、#511/#542 parser 边界、#515 治理规则、#519/#529/#525/#536/#548/#551 恢复测试族与静态门禁收敛、#544 视频测试共享 harness（净 -777 行）、#545 分层 CI 工具与棘轮、#476/#557/#534 warnings 清理、#549 preroll 几何提取、#559 运动评分夹具、#561 audio CLI harness、#566 review_attempts 示例，均见 §1.1；本轮新增 #565/#567/#569/#571/#573/#577/#579/#580/#583 已合入；随后 #588/#589/#590/#591/#592/#593/#594/#595/#596/#597/#598/#599/#600 已合入（#592 为本文件 r9；#589/#594 complexity gate 仅合入脚本/基线/文档与硬化，在 `f94b4ad` 复跑 PASS 307/76，未接入 `gates.json`/workflows；#596/#597/#600 仅改测试/文档）；其后 #602（`478ed3b`，改 production）、#606 本文件 r10、#601（`3af6cef`，privacy CLI fail-closed 测试）、#607（`f41aa89`，合成 context-edit 输入导出）与 #609（`306fd53`，复杂度门禁生产 scope 修正与 147/73 基线，见 §1.1）已合入；本轮 #603/#604/#605/#608/#610/#611/#612/#613/#614/#615/#616 与 5 份文档 #555/#563/#568/#570/#576 已合入（文档为草案/证据/边界记录，见 §1.1/§6），#617/#618/#562 等仍 OPEN；#578 x64 CI 草案 OPEN/CONFLICTING 未合入，#584/#587 已 CLOSED；其中 #545 的 workflows 仍为未启用草稿；complexity gate 仍未接入 `gates.json`/workflows（旧 307/76 仅历史重复计数，生产 scope 基线 147/73 不变）。

清单之外不无限寻找边缘 Bug：优先清空上表结构性风险与阻塞项，再评估下一批边界。

## 5. 证据矩阵与端到端基准契约

### 5.1 证据层级（不得互相替代）

| 层级 | 例子 | 能证明 | 不能证明 | 当前状态 |
|---|---|---|---|---|
| 合成/单测 | serde/几何/脱敏/纯函数表测试 | 局部逻辑与边界 | 线程、OS、真实设备、完整流程 | 已有大量；新增纯边界必须补 |
| 集成测试（Rust/Node） | host_bridge、contract_*、adapter-scene 等 | 模块组合与协议契约 | 真实 Chrome/OS 隔离/供应商 | 有；按 #489 基线旧 CI 只跑 34/168；#545 记录本地 Windows 层新增 24 个 Cargo 目标/457 测试，但草稿工作流未启用，GitHub CI 仍只跑旧 core |
| 真实 OS/设备 | Windows FFI、AppContainer、原生桌面/浏览器适配器 | OS 行为、权限与句柄生命周期 | 真实模型与完整端到端任务 | 部分测试存在；真实 AppContainer 正向验收与真实 Chrome 未完成；Windows x64 仅有 #545 本地分层测试记录，不构成隔离/FFI 验收 |
| 真实模型/供应商 | 操作者授权端点的在线调用 | 实际模型交互/协议兼容 | 不能替代离线确定性与安全检查 | 未纳入常规验证；需额外授权与隔离 |
| 端到端 | 本地确定性夹具完成“输入→模型/决策→设备/工具→恢复/取消” | 任务成功率、失败恢复、取消/资源回收、延迟、成本 | 真实供应商/真实传感器差异 | #498 已交付本地确定性契约夹具（`phase2_e2e_bench.rs`）；#552 增补 Windows 11 ARM64 隔离子进程 CPU/内存采样，随后 #597 扩展为每样本 4 轮预热 + 3 次独立子进程、每次 12 轮采样（共 36 次计量；描述性统计，非置信区间；非 Windows 仍 `unverified`，Windows x64/Linux、逐 Host 归因未测）；未接入 `npm test`/CI 执行，真实设备/供应商仍需额外前提 |

### 5.2 平台与 feature 分列

| 平台 | 状态 | 记录要求 |
|---|---|---|
| Windows 11 ARM64 | 已实测基线（#489/#490/#498 的构建/feature/部分测试与本地确定性 E2E；#552/#597 的 Windows 隔离子进程 3 样本 CPU/内存） | SHA、OS build、CPU/内存、rustc/cargo/LLVM、feature、命令、退出码、耗时与 target 大小 |
| Windows x64 | 部分实测：#545 在本地 Windows 11 x64 记录 fast-windows + integration-windows（`6259a826`；2,152 passed / 1 ignored，非 GitHub-hosted）；真实 AppContainer/Chrome/FFI 验收未完成 | 单独记录，不得由 ARM64 结果推断；本地层测试不得当作 OS 隔离或跨平台验收 |
| Debian x86-64 | 待 Astra 提供（Issue #481） | clean/incremental/no-op、feature 组合、代表性测试；按请求模板填写，不估填；WSL2 Ubuntu 上的 #248 树验证不是 Debian 或 GitHub-hosted Linux 证据 |
| macOS/Linux 其他 | 未测 | 明确不在当前支持/证据范围，除非单独验证 |

注：`docs/ci/BASELINE.md` 记录 WSL2 Ubuntu 上 #248 树的 Linux 层预合并验证；合入后的 `extended-linux` 未宣称 PASS，真实 Debian/GitHub-hosted Linux 与 distro Chromium 未验证。

### 5.3 少量完整可重复的端到端基准（先本地确定性）

执行更新（2026-12-31）：#498 已交付最小本地确定性夹具（`kernel/tests/phase2_e2e_bench.rs`、`docs/architecture/EVIDENCE-MATRIX.md`、证据 JSON）：覆盖成功/拒绝/失败分类、固定虚拟延迟、token 计数、checkpoint 恢复与 Stop 取消/资源回收；初版 CPU/内存明确未测，随后 #552（`7437f79`）增补 Windows 11 ARM64 隔离子进程单次 CPU/内存采样，再由 #597（`298ed43`，3 文件 +367/-80）扩展为每次 4 轮不计入的预热 + 12 轮采样、3 次独立子进程（共 36 次计量）并给出描述性 min/median/max/mean/variance/stddev，同步更新 `docs/architecture/EVIDENCE-MATRIX.md` 与证据 JSON；非 Windows 仍 `unverified`，Windows x64/Linux、逐 Host 归因与置信区间未测（当前 3 样本仅描述性统计）；仍未接入 `npm test`/CI 执行，且不是真实设备、浏览器或供应商证据。以下为基准契约要求，尚未全部实现。

- **环境**：自有隔离夹具（合成事件、临时目录、本地 loopback/模拟设备或适配器）、确定性模型（固定输入输出、无网络/无付费）、固定种子与时钟/手动时钟；记录精确 SHA、OS、feature、工具链、命令。
- **必需指标族**：
  1. 任务成功率（固定任务集的成功/失败/拒绝分类，不以忽略失败抬高成功率）；
  2. 失败恢复（不确定回执不重放、checkpoint/重启/恢复后状态一致）；
  3. 取消与资源回收（取消延迟、线程/句柄/临时文件/队列回收、Drop/关闭顺序）；
  4. 延迟（端到端与分阶段分位数，报告样本数与方差）；
  5. CPU/内存（进程峰值、target/工作集等，注明测量方式与干扰）；
  6. token 成本（固定模型输出/token 计数的确定性夹具；不调用付费接口）。
- **输出**：保留原始 JSON/日志在仓库外或小型可提交结果摘要；每个基准有基线 SHA 与前后对比；失败/超时/环境阻塞真实记录，不删样本。
- **真实设备/真实供应商**：单独列为扩展层，需要明确授权、隔离环境与预算；不能替代本地确定性层，也不能在常规 CI 运行。

## 6. 接口演进、传输与 RSI 边界

- **API 分层**：BASELINE §4 已给稳定候选/受控启用/内部但 pub 初判；公开面与兼容政策草案已由 #555 合入为 [API-POLICY.md](API-POLICY.md)（+108 行，明确“不是已生效承诺”；D-03 仍未决）。正式分级/迁移/弃用政策仍待 D-03；生效前不得据此改变公开可见性、签名、serde 形状、错误文案、默认值、feature/平台门控或持久化行为。
- **传输**：以能力/协议契约为边界，不按供应商堆 if 分支；[TRANSPORT-CONTRACTS.md](TRANSPORT-CONTRACTS.md)（#563，+146，草案待 D-05；不是协议实现优先级）给出能力/协议契约与离线测试接口草案；仍先做共享测试接口与离线一致性夹具，覆盖 Responses、Chat Completions、Messages 的流式/取消/超时/帧上限/错误脱敏/不重试语义；真实网络与付费接口验证另列，需授权，D-05 未决前不新增真实网络/付费调用。
- **RSI/研究方向**：[RESEARCH-BOUNDARIES.md](RESEARCH-BOUNDARIES.md)（#570，+89，草案；不是新增审批流程、门禁或治理规则）记录研究/RSI 实验的证据分级与记录边界；只记录已验证/未证明/预算/人工审查/失败结果，研究实验独立、可复现、不与产品质量指标混算，不成为绕过安全/授权/成本约束的理由。

## 7. 需要产品或安全决策的事项（记录并申请方向，不阻塞可逆工作）

| 编号 | 待决策问题 | 建议选项/影响 | 现状处理 |
|---|---|---|---|
| D-01 | 是否将模式脱敏/来源分类接入 JSONL、面板 `raw=1` 及其他模型/持久化路径？字段白名单、兼容性与 `raw=1` 语义如何定？ | (a) 保持现状并修正文档声明；(b) 接入白名单脱敏并补 canary/安全复核（可能改变日志/面板输出兼容）；(c) 分阶段先日志后面板 | 暂不改行为；威胁模型明确当前未接线；安全契约列为 P0-1 |
| D-02 | 哪些 feature 组合是受支持的 alpha 配置？`CONFIG.md` 与 `TESTING.md` 矛盾如何统一？`perf` 是否独立 feature、CLI RecordingDevice 如何保留？ | 明确支持矩阵并补 CI/测试假设修复；或收窄文档并门控 | 暂不改默认/门禁；只记录既有失败与矩阵；等方向 |
| D-03 | 公开 API 的稳定/实验/内部边界与兼容/弃用政策；是否承诺 semver？ | 写 API 政策，渐进收窄可见性 vs 保持现状 | 只做纯内部提取，不改公开路径/可见性承诺 |
| D-04 | 真实 AppContainer/Chrome/Windows x64 验收的资源与标准；哪些真实环境验证进入定期流程？ | 受控环境人工/定期验收，常规 CI 只跑离线/合成层 | 不放松 Untrusted 拒绝/不降级；只记录未验证项 |
| D-05 | Responses/Chat Completions/Messages 等传输适配的优先级与真实供应商边界 | 先共享契约测试，再按优先级实现离线适配；真实调用另行授权 | 不新增付费/真实网络测试；只做设计和测试接口 |

截至当前 `origin/main`（`343233c`，2026-12-31），D-01–D-05 均仍未决；#555/#563/#568/#570/#576 五份文档已合入，但只是草案/证据/边界记录，不构成决策或已实现能力；本次同步未发现这些方向的行为变更记录，也未解决任何安全/产品决策。

> 以上决策已同步到协作 Issue [#493](https://github.com/s772Au/HyperReactor/issues/493) 申请明确方向；它们不阻塞路线图中的纯提取、测试隔离、基线/证据文档与本地确定性基准建设。任何影响授权、拒绝、脱敏、持久化或外部协议的行为变化必须等明确方向并做独立复核。

## 8. 所有权、记录与回滚

- **分支与占用**：每项使用独立分支与 worktree；动工前 `git fetch origin`、核对最新 `main`、`gh pr list` 的文件占用与近期活跃分支；不修改开放 PR 文件；任务/占用/交接记录在协作 Issue（如 #469、#481）与仓库外报告。
- **PR 必填内容**：问题与证据、设计取舍、受影响模块、行为是否改变、基线 SHA、测试与性能证据、尚未验证事项、回滚方案、独立复核要求（安全/重构）。
- **每次只改一条边界**：重构 PR 与行为变更 PR 分开；安全行为变化独立复核；不自行合并，保持 PR 开放等待贡献者/维护者审查（write 协作者可自合并，但本工作流不自合并）。
- **治理规则**：#515 已把收敛、PR 粒度与仓库卫生规则写入 `CONTRIBUTING.md` 与 PR 模板（`cf61e67`）；后续 PR 按此执行。
- **回滚**：纯文档删除新增文件；纯移动/提取 revert 单提交恢复原文件、不迁移持久化状态；若未来涉及格式/协议变更，先写迁移与双读/回滚方案。

## 9. 本轮下一步检查清单

1. 三份分析文档与首批 #479/#486 已合入（见 §1.1），不再等待其复核或 CI；历史复核/验证记录保留。
2. 重抓占用并评估下一批：preroll geometry 已由 #549 合入（`8f98a3a`），不再重复提取；#248 仍 OPEN、未合入（Linux 脚本计数待 owner 刷新），合入后评估 testing/perf 纯移动；#397/#201/#196 仍 OPEN、未合入，清空后评估 DevicePump。`host/model_text.rs` 已由 [MODULE-BOUNDARIES.md](MODULE-BOUNDARIES.md) §10 审计为职责单一、非待提取候选（#576）。上一轮同步已核对 #548/#549/#502 均已合入（`1c3b4c9`/`8f98a3a`/`4a67035`，其中 #502 含 `ROADMAP.md` 更新）；本文件不修改 `ROADMAP.md`。本轮在途：#248/#578（OPEN/CONFLICTING）、#584/#587（CLOSED）、#574/#581/#582/#617/#618/#562 等 OPEN（只读 API 确认）；本轮 #603/#604/#605/#608/#610/#611/#612/#613/#614/#615/#616 与 5 份文档 #555/#563/#568/#570/#576 已合入（文档为草案/证据/边界记录，见 §1.1/§6）。#589/#594/#609 复杂度棘轮已合入脚本/基线与生产 scope 基线 147/73（旧 307/76 仅历史），`306fd53` 复跑 PASS 147/73；其后仅测试/示例/文档变更，未改 `kernel/src`/`scripts/ci`，本次未重跑；仍未接入 `gates.json`/workflows（#578 占用 + workflow scope，未启用）。观察：生产顶层同体函数仅余 3 组（其中 2 组被在途 PR 占用），暂不行动。
3. 与 Astra 同步 Issue #481：Debian x86-64 clean/incremental 构建与测试数据仍待提供，填入基线待提供表（不改写为已提供）。
4. 以 #498 本地确定性夹具为起点（不调用付费接口）：接入执行、扩展 CPU/内存与真实设备/供应商层均需单独 PR、授权与隔离；不把契约夹具当真实 E2E 证据。
5. 为 D-01/D-02/D-03/D-04/D-05 收集调用方/兼容证据并在协作 Issue 中申请明确方向；[API-POLICY.md](API-POLICY.md)（D-03）、[TRANSPORT-CONTRACTS.md](TRANSPORT-CONTRACTS.md)（D-05）、[FEATURE-MATRIX.md](FEATURE-MATRIX.md)（D-02）、[RESEARCH-BOUNDARIES.md](RESEARCH-BOUNDARIES.md) 等已合入的草案/证据/边界记录不构成决策；当前均未决，未决期间只做可逆工作。
6. 质量门禁：维护者确认门禁/开销/ruleset 后，由具备 `workflow` 权限者应用 `scripts/ci/workflows` 草稿（含 #578 的 x64 矩阵草案，其仍 OPEN/CONFLICTING、未合入），并先用真实 PR 观察一绿一红再改 required checks；#248 仍 OPEN、未合入，合入前不启用 Linux job。Clippy 棘轮基线已刷新为 705/243（Rust 1.99.0，可实跑 PASS），但 workflows 仍未启用、token 无 `workflow` scope；#589/#594/#609 complexity gate 已合入脚本/基线/文档、硬化与生产 scope 修正；#609 将基线更新为 147 warnings/73 keys（旧 307/76 仅历史重复计数说明），`306fd53` 复跑 PASS 147/73；其后未改 `kernel/src`/`scripts/ci`，本次未重跑；但未接入 `gates.json`/workflows（#578 占用 + workflow scope），不得写成已启用门禁。在此之前只称本地工具/草稿，不称阻塞 CI 已启用。

---

本路线图随证据更新；完成状态以每项 PR 的验证与复核记录为准，不以本文件或 PR 数量宣称目标完成。
