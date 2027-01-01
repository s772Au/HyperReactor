# GitHub 主线设计同步（2027-01-01）

## 同步来源

- 读取来源为 `origin/main`，当前远端 HEAD 已推进到 `2c2a89e3`，提交标题为 `research(duplex): add four-seed Speech Commands specialist follow-up (#828)`。此前的 #805–#809、#815，以及模型适配波次 #808，也已落在同一主线。
- 本记录只同步公开代码、Issue、PR 和设计文档。没有复制密钥、账号、原始音频、模型权重、供应商响应或本机绝对路径。
- `docs/coordination/CURRENT.md` 自身声明的核验基线为 `b8b8f783`，而当前远端 HEAD 已是 `2c2a89e3`。它是文档内的时间快照，不等同于当前远端 HEAD，后续复核必须重新 fetch 并以实际提交为准。

## 当前设计要求

远端 `ROADMAP.md`、`AGENTS.md`、`docs/DESIGN-COMPASS.md` 和
`docs/checkpoints/2026-12-29-trigger-directions.md` 给 Harness 的约束可以归纳为以下几项。

1. 先完成有时间戳的文字和语音打断、改口、取消与回执，再并行保持浏览器和桌面设备契约可用，随后接入动态音频/图像和本地专用算子。
2. 模型建议不能授予权限。Trigger 生命周期、Host 最终校验、撤权、取消、急停、释放和迟到结果处理必须保持在同一条路径上。
3. Harness 并行思维和 RSI 仍是可组合研究模块。分支必须有父版本、预算、证据和取消状态，合并只能选择经过核验的结果，不能重放设备动作或扩大权限。
4. RSI 实验必须保存旧版本与代表性任务，在相同输入和预算下比较基线与候选，使用未参与调优的任务，记录质量、成本、时延、越权、停止行为和失败样本，回归时回退并保留反例。
5. 研究性夹具只能证明夹具上的协议或接线。不能把合成多轮结果、同源投票或单机训练结果写成真实 ASR、产品质量、安全隔离或真实 RSI。

## DeepSeek 协作定位

远端路线图明确把三个 DeepSeek 订阅用于代码导航、测试和日志摘要、独立复核以及实验脚手架。它们协助运行时工作，但不得接收密钥，也不得绕过评审和 CI。当前本地实现与此一致，资源协作器只读选择 ready 槽位，真实请求由显式命令触发，Host 保留权限和停止控制。

本地能力台账继续以独立证据为准。当前 `current_level` 仍为 A4，但 `maturity` 明确是 MVP，不能视为完成。A1 受限任务、A2 未调优留出集对照、A3 受限流程提案和 A4 两个无人值守 append-only 周期已通过独立验收。A3 早期空响应被保留，直接 Provider 诊断显示 2048 输出预算在 reasoning 后以 `response.incomplete` 结束。任务级 4096 输出预算后，结构化提案捕获成功，`evaluate-process-proposal.mjs` 返回 `ok:true`。A4 的独立验收器和应用器只允许新增 `docs/tasks/deepseek-a4/` 文件，并已验证回滚和重新应用。后续硬化要求两个独立候选各五个周期、保留真实失败、独立检查回滚重应用和路径脱敏。远端 `docs/coordination/CURRENT.md` 仍把 H 组写成 A0，这个差异已保留为文档同步风险。

## 远端实验和公开边界

- [Issue #727](https://github.com/s772Au/HyperReactor/issues/727) 仍开放，目标是建立 GPUHub 上可复现的文字/音频 Ring2 fast-path 基线。验收要求包括提交 SHA、Python/PyTorch/CUDA/驱动版本、种子、可见 GPU、命令、时间、日志和产物路径，以及文字意图、打断、改口、回执顺序和重放确定性的固定夹具。规则基线可以独立成立，失败或不提升的模型实验也必须保留。
- Issue #727 的最新公开进展已经给出明确的失败边界。PR #748 的规则路径在固定合成回放上优于小型线性候选，候选在留出集为 3/12 且有 5 次误打断，因此停止继续训练和推广。PR #753 补上了可信 Program 经 `stage_audio` 和 `VoiceGate` 进入一个正式 Host 模型请求的回归，PR #755 把 Ring2 回放夹具固定为可校验的 JSON manifest。这三项都没有声称 ASR、麦克风、实时 Host 生产接线或模型质量。
- [PR #502](https://github.com/s772Au/HyperReactor/pull/502) 已合入多轮 Harness RSI 合成协议。`kernel/examples/evaluate_rsi_rounds.rs` 在固定夹具上验证校准生成、一次性留出分片、共享预算、回滚确认和停后审计。它是平台前置条件，不调用模型、Provider、网络或麦克风，不能提升 DeepSeek 的能力等级。
- [PR #570](https://github.com/s772Au/HyperReactor/pull/570) 的 `docs/architecture/RESEARCH-BOUNDARIES.md` 是非约束性的研究边界草案。它要求为研究结果标注离线复验、协议/夹具验证、未证明或失败/否定结果，记录环境、预算、数据拆分、人工复核和清理信息，不新增审批流程或产品门禁。
- 已在基于 `origin/main:ede82176` 的干净 worktree 中复跑 `research/duplex/fastpath`，7 个 Python 契约测试通过，规则回放 exit 0，`gate_sha256` 和 `determinism_digest` 已写入 `.orchestrator/evidence/deepseek-fastpath-platform-20270101-summary.json`。这次复跑仍只证明合成管线和回执接线，未运行模型，也不提升 DeepSeek 能力等级。
- 主线最新的 [#808](https://github.com/s772Au/HyperReactor/pull/808)/[#815](https://github.com/s772Au/HyperReactor/pull/815) 模型适配记录补充了三种子 GPUHub 融合复核。相同的 502 行 MINDs14 zh-CN 配对数据得到 accuracy 均值 0.940594、样本标准差 0.026196，macro-F1 均值 0.939703、样本标准差 0.032869，head-only P95 均值 0.146156 ms。主线明确把它保留为通用银行意图 specialist 证据，不晋级为 HyperReactor 的 stop/redirect/query/none 标签，也没有麦克风、重叠、改口或设备效果证据。摘要已保存到 `.orchestrator/evidence/deepseek-gpuhub-fusion-sync-20270101-summary.json`。
- 远端最新的 [#828](https://github.com/s772Au/HyperReactor/pull/828) 增加四种子 Google Speech Commands v0.02 specialist 复核。speaker-disjoint 验证集上 accuracy 均值 0.973604、样本标准差 0.004892，macro-F1 均值 0.970554、样本标准差 0.005814，head-only P95 均值 0.098325 ms。它仍只是英文短词 specialist，不证明会话意图、全双工打断、回声鲁棒性或 Host 回执，也不映射 HyperReactor 四类决策。

## 对本 Harness 工作的决定

- 保留 DeepSeek A2 的基线与候选对照，不把候选提示写回正式基线，直到补足更多独立质量样本。
- 保留 A3/A4 的流程候选和全部失败样本，继续把 `evaluate_rsi_rounds` 当作外部独立评估壳；A4 目前只是 MVP，应继续使用多候选无人值守循环，但不让模型改写验收标准、停止通道、权限或已接受基线。
- 任务排序对齐 Issue #727 和远端文字/语音优先路线。后续实验记录需优先覆盖打断、改口、取消、回执顺序、迟到结果和 abstention，并把模型结果与规则 fast path 分开。
- 远端文档出现旧基线或旧能力级别时，先记录 SHA、时间和差异，再用本地可重放证据和新的远端 fetch 复核，不把历史快照当作当前主线。
- 为防止能力台账漂移，`tools/validate-agent-capabilities.mjs` 现在要求处于 `candidate` 的 A3 任务必须带 `hold_reason` 和非空、可读取的证据列表。A3 已通过独立验收，A4 两个周期只建立 MVP，后续必须完成 `deepseek-a4-hardening-task.json` 的独立门禁才可申请提升。

## 复核命令

```powershell
git fetch --prune origin
git log -1 --oneline origin/main
npm run agent:validate
npm run check
git diff --check
```

本次同步后的本地结果为 `npm run agent:validate` 通过，DeepSeek Harness 定向 Rust 测试 3/3，通过显式参数的 A2 comparator，`npm run check` 通过，`npm run test:host` 的 170、94、43、69、35、12 组测试全部通过。宿主测试第一次在系统临时目录遇到 Windows ACL 失败，随后在仓库内可写临时目录重跑通过，这个环境差异仍保留在既有证据记录中。

A3 的空提案、范围路径错误和保护边界措辞错误样本均经 `tools/evaluate-process-proposal.mjs` 以非零状态拒绝并保留。修正任务提示后，4096 输出预算生成的提案通过全部固定检查，证明模型可以在受限边界内完成一次流程自我改进建议。

Host 的显式捕获现在额外记录最多 32 个去重的传输事件变体名称，并在桥接证据中以 `event_types` 保存。失败回合只保存有限的失败分类，不保存 Provider 错误正文。A3 成功回合记录了完整完成事件，事件诊断和任务级输出预算均不改变权限、取消或停止语义。

A4 已完成两个无人值守自我改进循环，这只构成 MVP。后续硬化 gate 已通过，但治理裁决尚未完成。DeepSeek 提出 `docs/tasks/deepseek-a4/heldout-sample-1.json`，独立验收器确认基线哈希、固定检查、权限、停止策略和回退字段未漂移，append-only 应用器只创建该新文件，第二个周期还完成了回滚和重新应用。新的硬化任务已完成两个独立候选各五个周期，共十个成功周期；独立收据评估器返回 `ok:true`，并保留 42 份失败收据、回滚/重新应用证据和路径脱敏结果。A4 仍保持 MVP，晋级决定提交治理 Issue #842。当前 A4 验证范围仍限定为该目录，不推导为源码、评估器或权限自修改。

