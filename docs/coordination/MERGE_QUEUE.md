# 合并队列

更新时间：2027-01-02 08:26 UTC
核验基线：`origin/main` `9d7cb69496ee5014a4bced0b6c4d11d101a962cf`

## 候选条件

进入候选区必须满足以下条件：

- head 已基于当前 `main` 重放，不能只看旧 base SHA。
- PR 的文件边界与 `CLAIMS.md` 一致，没有夹带私有资料或整工作树。
- 定向测试、必要的全量门禁、`git diff --check` 和许可证/密钥扫描均有结果。
- 至少一名未参与实现的复核者检查行为、拒绝路径、资源清理和回退条件。
- 合并后要刷新 `CURRENT.md`、`TASKS.md` 和 `CLAIMS.md`。

## 当前候选

当前候选（2027-01-02 01:16 UTC）：本账本以当前主线为基线，当前开放 PR 1 个：**#1170**（本账本刷新，docs-only），开放 Issue 9 个，无活动代码认领，仅 `docs/coordination/`。
- 最近合并：#1161 `fb9d0d02`（预算截断跨段 tool pair 连续分组，三项 hosted CI 全成功）；#1157 `0620b247`（view token 替换时清理旧 prepared block，三项 hosted CI 全成功）；#1148 `88cac20a`（Windows-only 测试门控）。
- 已关闭未合入并保留审查历史：#1136/#1133/#1125 stale；#1119 为 #1120 重复账本；#1093 为 #1088 重复候选；#1106 状态词汇研究由 #1105 当前主线覆盖。

## 待重查

开放的历史 `dsh/`、`feat/` 和旧 `codex-infra/` PR 包括本地媒体/模型、旧性能实验和 x64 CI 等方向。它们必须逐项确认 owner、真实调用方、当前 main 冲突和独立测试，才能选择重放、替代或关闭。开放状态不能推断可合入，也不能为占用 GPU 而强行推进。

## 明确不自动合并

- #493 的产品/安全选项需要决定，不能由协作者擅自选择。
- #717 只完成 typed refusal，正式 Firefox Host E2E 仍阻断。#738 仍是 ACL 所有权/恢复设计问题。
- #795 与 #789 已由其他协作线合入，原 #788 的变更已在 #795 重放并合入。本工程线未参与实现或安全评估。
- 真实供应商和真实 ASR 没有证据时不进入发布候选。GPUHub 规则基线与失败模型 A/B 已有公开证据，但不能写成模型或 ASR 验收。

## 2027-01-01 合并记录

- #909、#910、#911、#912、#913、#914、#918 和 #922 已依次合入当前 main。#921 已关闭为重复候选。
- #914 仅为 research-only advisory 文档。其合成指标没有完整 provenance，不能作为准确率、延迟、生产安全或发布门槛证据。
- 当前没有待合入的代码候选，本次治理刷新 #926 已合入。后续 PR 必须以 `1d31ff36a71a87e252cfc19581f6be4624908329` 为基线，先核对调用方、文件边界、定向测试和独立复核。


## 2027-01-01 研究记录

- #925 已合入当前 main，保持 research-only advisory。其 reference transcript、标签映射和 overlap abstention 边界不能进入发布门槛。
- 当前没有待合入代码候选；本次治理刷新 #926 已合入。后续候选必须以 `1d31ff36a71a87e252cfc19581f6be4624908329` 为基线并重新跑独立 CI。

## 2027-01-01 QA 治理续记（10:43 UTC）

- #966 已合入 `b6ee47fd`，恢复 #959 丢失的 4 个 kernel_contract 回归；#962 已合入 `69c90da6`；#958 已由 Governance 关闭未合入，其内容拆为 #977–#982 六个聚焦 PR。
- 自动关闭记录仅为 #957（与 #958 重复且代码等价），未自动关闭任何开放 Issue；#972 与 #738 保持 open，等待生命周期契约、独立复核与 Windows 特权实机证据。
- 10:53 UTC 时点的候选以当时清单为准（现以本页顶部 11:11 UTC 清单为准）；`docs/coordination/CURRENT.md` 同步记录开放 PR/Issue 与清理证据；#972 合入不关闭仍需 Windows 证据的 #738；#975/#989/#990/#987/#993/#995 已合入，预算批次文件认领已释放并进入 archive 下一波。

## 2027-01-01 QA 治理续记（11:11 UTC）

- #977、#978、#980 已合入主线；当前开放 PR 为 #968（docs-only）、#1000、#1001、#997，其中 #997 的 core CI 失败需作者修复，#1000/#1001 三项 CI 运行中。
- 协作者 Naqug 的账本提交 `2a9f67f7`/`83e428fd`/`5202b182` 曾被并发强推覆盖，现已通过 merge commit `e40ee4f8` 恢复到本分支祖先；当前候选与事实以本页顶部 11:11 UTC 快照为准。

## 2027-01-02 QA 治理续记（02:21 UTC）

- 核验基线为 `origin/main` `5363ca1f9178d36ffabe51d8b256867860ba3e2e`。当前开放 PR 为 0 个，开放 Issue 为 9 个，无活动代码认领，仅保留 `docs/coordination/` 共享边界。
- 自上一份台账后合入的代码与验证事实如下。#1178 `2f262758` 继续 Harness 时钟 floor，独立语义审查 PASS，三项 hosted CI 全绿。#1179 `d9e0b599` 为 durable audit journal 增加独占 writer lock，独立语义审查 PASS，三项 hosted CI 全绿。它的 advisory lock、路径别名和非合作 writer 限制已在 PR 中披露。
- #1183 `6c03674f` 让 panel URL 与 Host guard 使用实际绑定的 loopback 地址，独立语义审查 PASS，三项 hosted CI 全绿。审查发现的过时信任边界句子已拆成 #1187 `5363ca1f`，该文档 PR 只有一行修订，三项 hosted CI 全绿。
- 研究或账本提交 #1184 `95837d8d`、#1185 `6d362fb7`、#1186 `07bdc726` 和 #1188 `b0047bba` 均已合入。它们没有改变运行时授权边界，研究指标不能作为生产验收证据。
- #1179 与 #1183 均先重放到当时最新主线再核验。#1179 的本地 durable journal 测试在把 TEMP/TMP 指向可写目录后 14/14 通过，默认沙箱临时目录权限问题不属于产品失败。
- DeepSeek A2/A3 evaluator 语义债务仍由 Issue #842 追踪，A1 evaluator 没有被机械泛化。Issue #854 的多轮响应长度问题、#717 的 Firefox Host→Windows Job、#481 的 Debian 基线、#493 的 Phase 2 决策、#10 的审计归因与组合恢复继续保持未闭合。
- 当前没有待合入候选。后续 PR 仍需以最新 `origin/main` 重放，完成定向测试、默认门禁、`git diff --check` 与独立语义复核，再刷新本目录。

## 2027-01-02 QA 治理续记（05:57 UTC）

- 核验基线为 `origin/main` `3c24d9d6edd3aa6594d34a2dd21c6eec032c12e0`。当前开放 PR 5 个：**#1194**（`test: align parser replay and guard generation assertions`，head `54ee2436`；仅 2 个测试文件；三项 hosted CI 已全成功；非 QA 认领）、**#1198**（`test(host-bridge): pin stale observation and saturation refusals`；仅 `kernel/tests/host_bridge.rs`）、**#1199**（`fix: recognize prefixed negative-control checkpoint statuses`，head `e7d278f0`；修复 main 上 public checkpoint loader 不识别带前缀 negative-control 状态导致的安全测试失败；PR head 15 passed；仍要求显式 `allow_statuses`）、**#1200**（`test(security): pin every documented approval digest field`；仅 `kernel/tests/security.rs`）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个，无活动代码认领，仅 `docs/coordination/`。
- 最近合入：#1178 `2f262758`（Resident 时钟续接）、#1179 `d9e0b599`（audit journal 独占 writer 锁）、#1183 `6c03674f`（panel URL/Host 实绑定）三项修复均带先红后绿回归与独立复审 PASS，三项 hosted CI 全绿；#1187 `5363ca1f`（OBSERVABILITY 信任边界文档）及 #1188/#1190/#1192/#1193/#1195/#1196 研究/docs 合并保持。
- 当前没有待合入 QA 候选；后续若出现代码 PR，需以最新 `origin/main` 重放，并补充定向测试、默认门禁、`git diff --check` 与独立语义复核证据。

## 2027-01-02 QA 治理续记（06:38 UTC）

- 核验基线为 `origin/main` `f834ca0f40a03105b096e99c83696b71d3349750`。当前开放 PR 9 个：**#1194**、**#1198**、**#1200**、**#1201**、**#1202**、**#1203**、**#1205**（测试-only）、**#1204**（research MOT17 detector-proposal calibration head）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个，无活动代码认领，仅 `docs/coordination/`。
- 最近合入：**#1199** `f834ca0f`（public checkpoint loader 识别带前缀 negative-control 状态；原 head `e7d278f0`，base `3c24d9d6`；修复 main 上安全测试 1 failed/13 passed，PR head 15 passed；三项 hosted CI 全绿；默认 `allow_statuses` 仍仅 `advisory-candidate`）；#1178 `2f262758`、#1179 `d9e0b599`、#1183 `6c03674f`、#1187 `5363ca1f` 与研究/docs 合并保持。
- 当前无待合入 QA 代码候选；测试-only 与研究 PR 由维护方按自身门禁独立审查，本线不自动合并。

## 2027-01-02 QA 治理续记（08:00 UTC）

- 核验基线为 `origin/main` `0f9762f78da20ea327e03914c2d61082391d770f`。当前开放 PR 3 个：**#1194**（test-only，head `54ee2436`，三项 CI 成功，非 QA 认领）、**#1218**（research: top6-ensemble distillation seeds 233/234，head `2df237d4`；manifest 212 项、loader 安全测试 15 passed；非 QA 认领）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个，无活动代码认领，仅 `docs/coordination/`。
- 最近合入：#1214 `0f9762f7`（research）、#1211 `04bcf8a8`、#1208 `42ad4a0d`、#1204 `9cc9e26b`（research/manifest）、`d29e2327`（docs project decisions）、#1199 `f834ca0f`（public checkpoint loader 前缀 negative-control 状态），以及此前 #1178/#1179/#1183/#1187；当前 main 的 public checkpoint 安全测试 15 passed。
- #1198/#1200/#1201/#1202/#1203/#1205/#1206/#1207/#1209/#1210/#1213/#1215/#1217 已由维护方关闭未合并；本线不自动关闭 Issue，当前无待合入 QA 候选。

## 2027-01-02 QA 治理续记（08:26 UTC）

- 核验基线为 `origin/main` `9d7cb69496ee5014a4bced0b6c4d11d101a962cf`。当前开放 PR 2 个：**#1194**（test-only，非 QA 认领）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个，无活动代码认领。
- 最近合入：**#1218 `9d7cb694`**（research: top6-ensemble distillation seeds 233/234；manifest 212 项、原 head loader 安全测试 15 passed；仅 research 文件）；此前 #1214 `0f9762f7`、#1211 `04bcf8a8`、#1208 `42ad4a0d`、#1204 `9cc9e26b`、`d29e2327`、#1199 `f834ca0f` 保持。
