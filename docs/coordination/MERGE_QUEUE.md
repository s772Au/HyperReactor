# 合并队列

更新时间：2027-01-01 16:08 UTC
当前基线：`origin/main` `88f9e6e3a69dfe19fa6c8bc3495d835f2f3a7317`

## 候选条件

进入候选区必须满足以下条件：

- head 已基于当前 `main` 重放，不能只看旧 base SHA。
- PR 的文件边界与 `CLAIMS.md` 一致，没有夹带私有资料或整工作树。
- 定向测试、必要的全量门禁、`git diff --check` 和许可证/密钥扫描均有结果。
- 至少一名未参与实现的复核者检查行为、拒绝路径、资源清理和回退条件。
- 合并后要刷新 `CURRENT.md`、`TASKS.md` 和 `CLAIMS.md`。

## 当前候选

当前候选（2027-01-01 16:14 UTC 快照）：

- 当前开放 PR 共 3 个：**#1044** 协作账本刷新（本 PR，docs-only）、**#1049** obs Wave2 投影多槽修复（head `c2761d9f`，base `88f9e6e3`，仅 `kernel/src/obs/projection.rs`、`kernel/tests/obs.rs`、`docs/OBSERVABILITY.md`；红测基线 256 vs 300/1280；修复后 obs 56、obs_report 22、lib 487/1 ignored、fmt/Clippy ratchet/complexity/all-targets 通过；独立复核 PASS；GitHub unix/trigger 通过、core 运行中）和 **#1048** obs 并行候选（head `df4136ad`，base `88f9e6e3`；Governance 决定暂缓，将在 #1049 合入后关闭为 superseded 并保留分支/证据）。#1043 已合入 `b16b3d6b`（三项 CI 全绿，独立复核 PASS；trim 7、request_cache 28、budget、fmt/Clippy/complexity/all-targets 通过）并从候选移除；#1040 已合入 `b63ea13b`（三项 CI 全绿）并从候选移除。#1034 已由作者关闭以避免与 #1033 的 docs/coordination 重叠，分支/提交保留，其 Dragonrange 摘要已纳入 CURRENT。
- 已关闭未合入并保留分支/提交：**#1034**（作者为避让 #1033 文档重叠关闭，证据转入 CURRENT）。已合入并在候选外：**#1040** 饱和预算修复合入 `b63ea13b`；**#1033** 账本合入 `9f1f4f09`；**#1041** MOT17 motion gate 文档合入 `aca40f58`；**#1035** P1 后续合入 `d8a2fa67`（原 head `3e75f634`）；**#1037** ASR head Pareto 合入 `5e81e2bd`；**#1031** CatchUp 契约上限修复合入 `c4a6c206`（PR head `dc0805a5`，独立复核指出多槽总预算/TickEvent 上限/文档仍需跟进）；**#1030** 治理账本合入 `715514fd`；**#1029** triggers Wave2 契约边界修复（单原子提交 `1951d00a`，2 文件，两条红绿回归，独立复核 PASS）已在三项 CI 全绿后合入 `17692d25`；**#1028** chrome 测试合入 `f1d282da`（三项 CI 全绿）；**#1026** 治理账本合入 `da9f1158`（PR head `635fb8a3`）；**#1024** QA obs 批次（4 个原子提交 `40c870e1`/`7596d5e1`/`aa1cf166`/`b81e2f60`，独立复核最终 PASS）已在三项 CI 全绿后合入 `6dccea93`；**#1018** browser 修复合入 `8f22f622`（三项 CI 全绿）；DIS optical-flow 文档 `71b1624e` 已推进；**#968** 账本合入 `d441c8b3`；**#1008** archive 批次合入 `41f2fcb1`；**#1010** 合入 `106e1f17`；**#997** 合入 `ab2e3962`；**#1001/#1002** 已合入；**#1000/#1005** 由 Governance 关闭为 superseded 并保留分支/提交证据。

此前 06:22 UTC 及更早的合并记录保留在下方历史段落；新候选以当前基线和当前候选清单为准。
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
