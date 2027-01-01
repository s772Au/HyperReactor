# 合并队列

更新时间：2027-01-01 17:59 UTC
当前基线：`origin/main` `19fc338b8c7b5e8e3638e184ce8329d7204a853b`

## 候选条件

进入候选区必须满足以下条件：

- head 已基于当前 `main` 重放，不能只看旧 base SHA。
- PR 的文件边界与 `CLAIMS.md` 一致，没有夹带私有资料或整工作树。
- 定向测试、必要的全量门禁、`git diff --check` 和许可证/密钥扫描均有结果。
- 至少一名未参与实现的复核者检查行为、拒绝路径、资源清理和回退条件。
- 合并后要刷新 `CURRENT.md`、`TASKS.md` 和 `CLAIMS.md`。

## 当前候选

当前候选（2027-01-01 17:59 UTC 快照）：

- 当前开放 PR 共 1 个：**#1053**（本账本刷新，docs-only）。**#1062** CatchUp 终态债修复（原 head `96484b85`，base `d7949809`，5 文件）已在独立复审 PASS（无 must-fix）与三项 CI 全绿后合入 `4ca385d7`，`qa-catchup-terminal-debt` 认领释放；同一认领范围转入新的 `qa-catchup-source-rearm` 短期认领（source 热改 arm 静默清空 CatchUp 待办与累计账本，P2，先红后绿）。独立语义复核还复现 Periodic→Signal 时 `tick_ledger.fires` 混入非 Periodic fires（opportunities=1、fires=2），该候选未 PASS，需修后再审。**#1055** Resident TickEvent 排空（原 head `438bf329`，base `6cd272cc`，仅 kernel/src/resident.rs）已在三项 CI 全绿后合入 `3062b133` 并释放 qa-resident-tick-events 认领；#1056 budget 饱和压缩修复已合入 `8dcd5fa6`（Governance review PASS + 三项 CI 全绿；budget 33/lib budget 16/check/fmt/clippy/complexity 通过）并释放 qa-budget-saturated-plan 认领；#1052、#1059 均已作为 superseded 关闭未合入；#1044 协作账本刷新已合入 `7e7386f7`（协作者刷新 head `b9915ae0` 后合并）；#1049 obs Wave2 已在 `e7b906a0` 合入（原 head `c2761d9f`，三项 GitHub CI 全绿、独立复核 PASS，精确本地 obs 56、obs_report 22、lib 487/1 ignored；早先台账中的 obs 54 是旧计数误报，已由 c2761d9f 的复现结果纠正）；#1048 已关闭未合入并保留 superseded 证据；#1043/#1040 均已合入并从候选移除。主线随后合入 #1062 `4ca385d7`，最新研究基线为 `19fc338b`；当前快照以 17:59 UTC 为准。
- 已关闭未合入并保留分支/提交：**#1048**（被 #1049 superseded，保留 live-set 方案及审查记录）；**#1034**（作者避让文档重叠，证据转入 CURRENT）。已合入并在候选外：**#1062** `4ca385d7`；**#1055** `3062b133`；**#1056** `8dcd5fa6`；**#1044** `7e7386f7`；**#1049** `e7b906a0`；**#1040** `b63ea13b`；**#1043** `b16b3d6b`；**#1033** `9f1f4f09`；**#1041** `aca40f58`；**#1035** `d8a2fa67`；**#1037** `5e81e2bd`；以及历史记录中的既有合并。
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
