# 合并队列

更新时间：2027-01-01 09:43 UTC
当前基线：`origin/main` `2e90b92df73bfc6171ba8e89d95e94e82ec6c027`

## 候选条件

进入候选区必须满足以下条件：

- head 已基于当前 `main` 重放，不能只看旧 base SHA。
- PR 的文件边界与 `CLAIMS.md` 一致，没有夹带私有资料或整工作树。
- 定向测试、必要的全量门禁、`git diff --check` 和许可证/密钥扫描均有结果。
- 至少一名未参与实现的复核者检查行为、拒绝路径、资源清理和回退条件。
- 合并后要刷新 `CURRENT.md`、`TASKS.md` 和 `CLAIMS.md`。

## 当前候选

当前候选（2027-01-01 09:19 UTC 快照）：

- **#966** `test(trigger): restore regressions for periodic catch-up fixes`：3 个原子测试提交，仅改 `kernel/tests/kernel_contract.rs`，用于补齐 #959 合入时丢失的 4 个回归；本地 `kernel_contract` 52 项通过，等待 GitHub CI 与独立复核。
- **#962** `perf(trigger): use scheduler model buckets directly`：触及 `kernel/src/triggers.rs`，有未解决的退休槽 expiry 无效唤醒审查意见，不作为可合入候选；在它处理前 admission 批次（含 legacy periodic 修复）暂不推送以免文件重叠。
- **#958** `fix: harden audited runtime paths and enforce CI ratchets` 与 **#963** research/harness evaluator：保持开放，等待各自文件边界、CI 与独立复核。
- **#959** 已合入 `842b0a7d`，但外部单提交丢失回归且破坏原子提交门禁；只能由 #966 补测试，不能改写已合入历史。**#960** 文档刷新已被 Governance 关闭并由当前刷新取代。

此前 #779–#922 合并记录保留在历史段落；后续审核以当前基线为准。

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

## 2027-01-01 QA 治理续记（09:19 UTC）

- #957 以与 #958 代码等价、仅缺 main 已合入研究文档的证据自动关闭为重复项；评论保留 #958 引用与重开条件。#958/#956/#938 随后由 Governance 关闭，#956 曾合入后退回。
- #966 是当前唯一由本 QA 线提交的代码候选（测试补救）；#962 占用 `kernel/src/triggers.rs` 期间，本地 admission 批次不推送。
- #967 记录 Rust 1.99/1.101 Clippy baseline drift（#958 CI ratchet 线相关）；在 pin 工具链、独立复核差异与刷新基线前不视为可关闭，也不作为代码候选。

## 2027-01-01 QA 续记（09:43 UTC）

- `#962` 已合入 `69c90da6`，释放 `kernel/src/triggers.rs`；`#958` 已关闭未合入。当前候选快照：**#975** admission 批次（3 原子提交，base 2e90b92d，本地 452 lib/定向测试/all-targets 通过，等待 CI/复核）、**#966** 回归补测（3 个测试提交，三项 CI 已全绿）、**#968** 账本刷新、**#970** Slice 2、**#973** mixed-load 租约测试、**#972** ACL drop 回收（Windows 特权回归未验证，且不完整覆盖 #738）、**#963** research。
- 不自动关闭仍涉及设计/安全边界或证据不足的项；#972 与 #738 保持 open，等待独立复核与 Windows 实机证据。
