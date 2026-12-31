# 本地模型适配接续点（2026-12-31）

这份检查点记录双卡 GPUHUB 训练波与 HyperReactor Trigger 接线的公开边界。它不包含访问凭据、原始音频、私有轨迹或模型权重。

远端主线接续时以 `docs/DESIGN-COMPASS.md`、`docs/RESOURCE-ORCHESTRATION.md`、`docs/checkpoints/2026-12-31-collaboration-plan.md` 和 `ROADMAP.md` 为设计与资源边界。本文只补充本次模型适配的增量，不复述或替代这些主线文档。

## 目标与设计要求

- 文字和语音全双工先验收打断、改口、部分转写、并行进度和停止回执。
- 文本、语音、融合、目标识别和运动预测都以 Trigger 建议或观测形式进入 Host。模型输出不能改变权限、直接调用设备、绕过新鲜度、撤销、急停或回执校验。
- 目标识别只返回只读坐标与存在性观测。运动网络只返回可撤销的预测。下一帧或下一条观测到达后必须重新校正。
- Ring2 适配器输出 `hyperreactor.trigger.model-advice/1`。部分输入、冲突、旧版本、过期观测和低置信度分别产生 `defer` 或 `abstain`，所有记录的 `execution_authorized` 都为 `false`。
- 训练与部署需要提交 SHA、数据摘要、配置、GPU 资源、种子、P50/P95/P99、失败和拒答计数。公开树只保留代码、夹具、哈希和脱敏指标。

## 已完成的本地波次

`research/duplex/hyperreactor/` 收录可复核的源代码、`training_plan.json`、`coverage.json` 和 Host/Voice 集成摘要。GPUHUB-A 与 GPUHUB-B 各探测到两张 RTX 4090D、32 个 CPU 线程和约 119 GiB RAM。队列结束时没有活动租约，审计序列 1–249 连续，目标、运动、真实语音和文字复核结束时没有活动租约。

- 冻结 Whisper-small 与多语 DistilBERT 的文本、语音和配对融合头
- MINDs14 zh-CN 的通用语音、文本和跨模态 specialist
- `stop`、`redirect`、`query`、`none` 四标签 HyperReactor 夹具融合头
- 只读目标识别与常加速度运动预测
- 24,576 个合成双模态前缀决策的因果策略回放
- Host `host_llm` 164/164、Voice Control 53/53，以及无设备副作用的正式 Host 夹具自测

## 三种子跨模态复核

GPUHUB-A 的 GPU0 运行 seed45，GPUHUB-B 的 GPU0 和 GPU1 并行运行 seed46 与 seed47。三次运行使用同一份 502 行 MINDs14 zh-CN 配对数据，数据摘要为 `cea0246e1a54afe5a3ab9d9542baa53c7cb45fc8f4e28e7872ebafefb25ba99d`。accuracy 的均值为 0.940594，样本标准差为 0.026196，范围为 0.910891–0.960396。macro-F1 的均值为 0.939703，样本标准差为 0.032869，范围为 0.901803–0.960391。三次运行的 head-only P95 均值为 0.146156 ms。

完整的脱敏结构化记录见 `research/duplex/hyperreactor/evidence/minds14-fusion-followup-seeds45-47.json`，复核说明见 `research/duplex/hyperreactor/evidence/MINDS14-FUSION-FOLLOWUP-20261231.md`。seed 之间的差异足以说明随机划分方差，最高单次结果不能作为晋级依据。该模型仍是通用银行意图 specialist，不是 HyperReactor 的停止、改口、查询或无意图标签。

## 目标、运动与真实语音复核

目标识别追加 seed41，中心 MAE 为 0.035364，存在性 precision/recall 保持 1.0。运动预测追加 seed43，模型 MAE 为 0.779850 px，常速度基线 MAE 为 2.170220 px。两者都在合成场景和轨迹上复核，坐标仍是只读观测，预测仍需新观测校正。脱敏记录见 `research/duplex/hyperreactor/evidence/specialists-followup-seeds31-41-37-43.json`。

GPUHUB-A 和 GPUHUB-B 又各完成一组 MINDs14 zh-CN 真实短语音频 seed45/46。原始 14 类标签被保留，accuracy 均值为 0.717822，样本标准差为 0.007001，macro-F1 均值为 0.719998，样本标准差为 0.006543，head-only P95 均值为 0.186484 ms。脱敏记录见 `research/duplex/hyperreactor/evidence/minds14-audio-followup-seeds45-46.json`。这是真实语音数据上的通用银行意图证据，不能映射为 HyperReactor 的 stop、redirect、query、none，也没有证明麦克风、在线 ASR、部分/修订转写、重叠、回声或打断行为。

本轮结束时队列 revision 为 223，digest 为 `d056a9e5e8c3a81a6efd88b65ea81c81e37e715e481c958017a0c44c0489f2a1`，活动租约为 0，审计序列为 1–243，两台 GPUHUB 临时目录已清理并验证为空。

## 文字复核与全双工压力回放

GPUHUB-A 与 GPUHUB-B 又完成 MINDs14 zh-CN 文字 specialist seed45/46。原始 14 类标签被保留，accuracy 均值为 0.930693，样本标准差为 0.028004，macro-F1 均值为 0.927329，样本标准差为 0.031633，head-only P95 均值为 0.117762 ms。它仍是通用银行意图文字证据，不能证明 HyperReactor 四标签决策模型。脱敏记录见 `research/duplex/hyperreactor/evidence/minds14-text-followup-seeds45-46.json`。

现有 effect-free fusion adapter 做了 7 个确定性 partial、revision、conflict、interrupt 和 threshold 回放。结果为 `defer=1`、`abstain=4`、`suggestion=2`，所有结果 `execution_authorized=false`，且没有自动执行调用。当前最终 stop 只产生建议，可信 Host 仍负责 Stop、取消、新鲜度和回执。完整记录见 `research/duplex/hyperreactor/evidence/trigger-adapter-stress-replay-20261231.json`。这不是麦克风、ASR、并发或设备效果测试。

本轮结束时队列 revision 为 229，digest 为 `19882ad8a39c70108da76cb6d810f5ee9d1e920f7a416ed21a8d773bb74499ea`，活动租约为 0，审计序列为 1–249，两台 GPUHUB 临时目录已清理并验证为空。

## 证据解释与待证条件

四标签夹具的 100% 结果只证明架构和标签路径，音频是受控音调/噪声代理，文字来自 48 行手写夹具。MINDs14 是通用银行意图任务，不是 HyperReactor 的停止、改口或查询标签。目标和运动结果来自合成场景。它们不能证明麦克风、ASR、说话人重叠、回声、真实轨迹、全双工延迟或真人打断质量。

晋级前需要独立编写的多语种、多说话人、部分与修订转写、重叠/回声、真实目标轨迹和 Host 回执回放。任何模型分数都不能替代可信 Stop 路径，也不能放宽资源、权限或停止条件。



