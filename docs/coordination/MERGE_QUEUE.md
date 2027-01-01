# 合并队列

更新时间：2027-01-01 09:50 UTC
当前基线：`origin/main` `487a684b2ac7465f4b5152d36bed84049538d574`

## 候选条件

进入候选区必须满足以下条件：

- head 已基于当前 `main` 重放，不能只看旧 base SHA。
- PR 的文件边界与 `CLAIMS.md` 一致，没有夹带私有资料或整工作树。
- 定向测试、必要的全量门禁、`git diff --check` 和许可证/密钥扫描均有结果。
- 至少一名未参与实现的复核者检查行为、拒绝路径、资源清理和回退条件。
- 合并后要刷新 `CURRENT.md`、`TASKS.md` 和 `CLAIMS.md`。

## 当前候选

当前候选（2027-01-01 09:50 UTC 快照）：

- **#975** QA admission 批次（`qa/admission-wave1`，3 个原子提交，base 2e90b92d，5 文件）：本轮新提交；本地 452 lib/定向/all-targets 检查全通过，GitHub trigger/unix 已通过、core 运行中；等待独立复核，不自动合并。
- **#977–#982** 为 #958 拆分出的 6 个单一职责候选：CI ratchets、audit journal 解耦、Chromium allowlist、Windows mitigations、EncodedBodyCache 边界、Clippy cleanup；均基于 b6ee47fd，等待各自当前头 CI 与独立复核。
- **#973** mixed-load 租约测试、**#963** research-only evaluator、**#970** Harness Slice 2（base 69c90da6、当前 dirty，需 rebase）、**#972** ACL drop 回收（Windows 特权回归未验证且仅部分覆盖 #738）保持开放；**#968** 为本账本刷新。
- 已合入/关闭，不再列为候选：**#962** 合入 `69c90da6`、**#966** 合入 `b6ee47fd`、**#939/#940** 已合入；**#956** 合入后 revert `226965c7`；**#958/#938/#960** 已关闭未合入；**#949** 合入后 revert `e48f6f02`。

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

## 2027-01-01 QA 治理续记（09:50 UTC）

- #966 已合入 `b6ee47fd`，恢复 #959 丢失的 4 个 kernel_contract 回归；#962 已合入 `69c90da6`；#958 已由 Governance 关闭未合入，其内容拆为 #977–#982 六个聚焦 PR。
- 自动关闭记录仅为 #957（与 #958 重复且代码等价），未自动关闭任何开放 Issue；#972 与 #738 保持 open，等待生命周期契约、独立复核与 Windows 特权实机证据。
- 基线更新后，当前候选以本页顶部 09:50 UTC 清单为准；`docs/coordination/CURRENT.md` 同步记录开放 PR/Issue 与清理证据。
