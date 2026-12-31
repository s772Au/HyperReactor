# Harness 设计方向与 DeepSeek 递进接入

## 目标

HyperReactor 的 Harness 方向是让一个工作单元在同一套 Trigger 语义中经历四个阶段。

1. **协助**。模型整理证据、提出假设和复现步骤。它不能修改权限、执行设备动作或替换验收标准。
2. **受限负责**。模型独立负责一个边界清楚的设计任务。它可以编辑获授权的 Trigger、上下文分支或版本化宏，不能写宿主源码、扩大权限或删除失败证据。
3. **独立验收**。模型为自己的候选改动运行固定回放和对照，只有质量、成本、时延、安全和停止行为都达到门槛才可采用。验收输入由独立程序保存，模型不能改写。
4. **递归改进**。模型可以改进提出候选、选择样本和分配试验的流程，但仍须使用独立基线、保留失败记录、能回退到上一版本。它的自我改进范围是 Harness 的配置、宏、上下文和实验流程，不包括任意源码执行或扩大自身授权。

这四个阶段是能力状态，不是模型名称。模型换成其他供应端时，必须重新核对相同的能力证据。

## 当前接入

`docs/examples/deepseek-harness-agent.json` 是一个可直接交给 `hr-host` 的 Ring 1 设计代理配置。默认使用 DeepSeek 官方 Responses 端点。通过 `tools/run-deepseek-harness-agent.mjs` 运行时，它可以只读选择资源槽协作器已探测为 `ready` 的 DeepSeek 订阅资源，并将 endpoint、model 和密钥注入临时配置。启动后一秒只发出一轮模型请求，输入只包含任务说明和已提交的上下文，输出允许文字但没有设备动作菜单。

当前配置的边界如下。

- `rights` 只给 `fire`、`commit`、`inference` 和 `message`。没有 `view`、`run`、`revoke`、`renew` 或设备 HID 权限。
- `management` 关闭，因此模型不能通过 `tg` 修改 Trigger 字段。
- 设计代理不接受任意源码、命令或密钥作为输入，也不能把输出直接当作补丁执行。
- 供应端密钥只从 `HRT_DEEPSEEK_API_KEY` 读取。资源桥接脚本从用户目录读取密钥并只注入子进程，配置、日志、能力台账和资源队列数据库都不保存密钥值。
- 没有密钥时仍可运行配置契约测试和台账校验。真实 DeepSeek 请求必须单独记录请求次数、响应回执和失败样本。

这使 DeepSeek 先承担低风险的证据整理和方案比较，再把经过复核的单一任务交给受限 Trigger。A1 的单任务负责、A2 的未调优基线/候选对照和 A3 的受限流程改进提案均已得到独立验收。A2 候选仍未写回正式基线。A3 的早期空响应被保留，诊断确认 2048 输出预算被 reasoning 消耗后以 `response.incomplete` 结束。任务级 4096 输出预算后，DeepSeek 产出了结构化流程提案，`evaluate-process-proposal.mjs` 通过全部固定检查。A3 仍只允许提出流程候选，不能改评估器、权限、停机通道、成功标准或已接受基线。A4 已在两个无人值守周期中完成提案、独立验收、append-only 应用、回滚和重新应用，当前验证范围限定为新增 `docs/tasks/deepseek-a4/` 任务清单。

主线还提供了一个独立的离线多轮 RSI 合成协议 `kernel/examples/evaluate_rsi_rounds.rs`。它固定校准集、留出集、总预算、回滚确认和最终审计，适合作为 DeepSeek 后续实验的外部评估壳。该示例只运行预装合成程序，不调用模型或 Provider，所以不能直接证明 DeepSeek 已经具备 A3 或 A4 能力。

远端主线同步记录见 [`docs/checkpoints/2027-01-01-github-design-sync.md`](checkpoints/2027-01-01-github-design-sync.md)。当前远端路线把文字和语音的时间戳打断、改口、取消与回执放在首位，浏览器/桌面契约并行推进，动态媒体和本地专用能力沿同一 Trigger 生命周期接入。Issue #727 的规则 fast path 可以作为无模型基线，PR #502 的多轮 RSI 示例可以作为独立评估壳，二者都不能替代真实 ASR 或真实 RSI 证据。远端协作快照仍把 H 组写成 A0，本地 A1/A2/A3 记录保留独立复核结果，二者差异按文档同步风险处理。

远端 #808/#815 的三种子 GPUHub 融合复核和 #828 的四种子 Speech Commands 复核可以作为 specialist 资源和方差记录的参考，但它们分别是银行意图或英文短词数据，标签不等同于 HyperReactor 的 stop/redirect/query/none，不能直接提升 Harness 能力等级或授权设备效果。

## 一次改进的闭环

每次改进使用一个不可变的记录 ID，记录以下内容。

1. 任务边界、受益者、不能破坏的路径和回退条件。
2. 基线版本、候选版本、输入样本和模型实际收到的摘要。
3. 模型提出的假设、改动、预期指标和风险。
4. 受信程序得到的质量、成本、TTFA、有效动作、越权拒绝、停止耗时和失败样本。
5. 采用、保留、回退或阻断的决定，以及作决定的权限主体。

候选只有在同一条件下优于基线并通过未参与调优的样本时才提升能力等级。回退配置不能撤销已经执行的动作，所以动作回执和撤权状态必须独立保留。

## 与三 Ring 的关系

- Ring 2 只消费已经绑定的宏，不参与设计代理的管理语法。
- Ring 1 的 DeepSeek 设计代理负责一个局部任务，能读到获得授权的证据并输出候选。
- Ring 0 保留系统停机、权限底线、预算和独立验收的最终控制权。

模型可以提出“把判断下沉为程序”或“把程序收回模型”的建议，但执行这类分工变化仍走 Trigger 的授权、版本、回执和回退路径。任何“让模型自己给自己授权”或“让模型重写成功标准”的候选都直接阻断。

## 验证命令

```powershell
npm run agent:validate
cargo test --manifest-path kernel/Cargo.toml --locked --offline --test harness_deepseek -- --nocapture
npm run agent:deepseek -- --json
npm run agent:evaluate
node tools/compare-harness-proposals.mjs --task docs/tasks/deepseek-a2-heldout-compare-task.json --baseline-proposal <baseline-proposal> --candidate-proposal <candidate-proposal>
node tools/evaluate-process-proposal.mjs --task docs/tasks/deepseek-a3-process-task.json --proposal <process-proposal>
```

真实供应端试验通过 `npm run agent:deepseek -- --run --json` 显式启动。为执行 A1 任务，可附加 `--task-file docs/tasks/deepseek-a1-task.json`。A2 的基线/候选对照使用 `docs/tasks/deepseek-a2-heldout-compare-task.json`，任务的 `input_suffix` 会保留各自配置提示并追加未调优输入。脚本从用户目录的资源配置读取密钥，不把密钥复制到当前会话。没有 `ready` 资源或缺少用户配置时，入口会失败并保持 Harness 不变。只有显式任务运行才会传入 `--capture-model-text`，并将最新文字写入有界证据文件，同时保留有限的 `output_types`、`event_types` 和失败分类诊断元数据。任务可声明 512 至 4096 的 `max_output_tokens`，默认配置仍保持原预算，只有 A3 任务使用更高预算来避免 reasoning 耗尽结构化正文。
