# HyperReactor 项目决策记录

状态：执行基线  
记录日期：2027-01-02  
基线：`main`（以提交历史与当前架构文档为准）

本文记录 HyperReactor 的项目级架构、安全、研究边界与发布口径。本文中的“决定”是项目约束，不是某个局部 Issue 的临时建议。实现必须与本文、`AGENTS.md`、`ROADMAP.md`、`docs/ARCHITECTURE.md` 及相关架构文档保持一致。

## 1. 核心分层

### 1.1 HyperReactor Core 是底层运行时

HyperReactor Core 负责：

- Trigger、调度、生命周期与时钟；
- 权限、撤权、取消、急停与提交点复查；
- Effect 执行边界、receipt、恢复与 no-replay；
- Budget、History、Checkpoint、Archive；
- Device、Browser、Transport、Model、Program 的抽象契约。

Core 不得直接依赖或包含：

- Harness、RSI、自我改进流程；
- DeepSeek 或任何具体模型 provider；
- 研究任务、训练脚本、checkpoint 研究记录；
- 上层 proposal/evaluator/worktree 编排；
- 浏览器厂商、具体网络客户端或具体部署策略。

依赖方向必须保持为：

```text
Harness / RSI / Research / Model orchestration
                    ↓
      ModelProvider / Program / Device / Transport contracts
                    ↓
              HyperReactor Core
```

Harness、RSI 和研究模块只能依赖 Core，不能反向污染 `kernel` 或 Host。

Ring（Ring 0/1/2）属于 Harness 的规范/上层策略，不属于 Core。Core 不得继续内嵌 Ring 等级、默认档、身份字段或 Ring 暴露策略；现有耦合按 [Ring 与 Core 的边界](RING-HARNESS-BOUNDARY.md) 分阶段剥离。Ring 不只对触发大模型生效：其他神经网络、本地部署小模型、程序与模型是同级执行目标，同受 Ring 规范约束（更偏规范，后续可量化）。默认方向由 Harness 拥有：Ring 2 使用宏、无 Trigger 工具；Ring 1 简易 Trigger 工具；Ring 0 完整 Trigger 定义；只有明确实验证明快层能承载更多非宏/Tg 能力时才逐步加回。

### 1.2　适配器必须位于 Core 之外

浏览器、桌面设备、网络传输、模型 provider、SQLite、图像编解码和研究工具均应通过独立 adapter 或上层模块接入。

- Chrome、Firefox、headless/headed 属于 Browser adapter 与运行配置；
- ureq 或其他 HTTP 客户端属于 Transport adapter；
- OpenAI-compatible、DeepSeek 或其他 provider 属于 ModelProvider adapter；
- 程序、专用模型和外部引擎通过 Program/Model contract 接入；
- 上层策略不得改变 Core 的安全上限。

## 2. 脱敏与外发数据

项目必须把现有 redaction 机制接入所有相关外发出口：

- JSONL observation 日志；
- durable audit journal；
- panel 的 raw 数据出口；
- 生产 Host 组装的模型输入；
- 错误文本、调试输出与回执。

必须保留：

- API key、Bearer/JWT、cookie、私钥、密码、URL 凭据等模式检测；
- JSON 字段递归脱敏；
- URL 凭据和敏感参数脱敏；
- 密码框写入拒绝；
- 敏感 payload 的确认/拒绝规则。

模式匹配不能被描述为通用 PII 识别。姓名、地址、病历和其他非模式化机密不应被宣称为已自动识别。

当前状态：机制存在，但全链路强制接入尚未完成。

## 3. Effect 执行与 receipt

Effect receipt 是 Effect 执行协议的一部分，等价于函数调用的返回值和错误码，不属于 Harness、RSI 或自我改进流程。

每个 effect 至少记录：

- `effect_id`；
- `round_id`；
- `call_id`；
- 操作类型；
- 参数摘要；
- 提交与完成时间；
- 状态；
- 结果或错误码。

状态至少包括：

```text
accepted / applied / rejected / failed / uncertain
```

Round abort 时必须显式列出：

- 已收到 receipt 的 effect；
- failed/rejected effect；
- 缺失 receipt 的 effect；
- uncertain effect。

下一轮模型输入可以携带结构化 receipt/tool result。Uncertain 只能作为事实输入，不得触发自动重放。物理 effect 与 round/receipt 的关联不得依赖时间戳或事件顺序猜测。

当前状态：契约方向已确定，代码实现仍待完成。

## 4. ACL 与隔离策略

ACL 的具体策略属于 Harness 或上层部署策略，不得硬编码为 Core 的单一产品选择。

上层可以选择：

- Host-owned temporary directory；
- caller-owned guarded path；
- caller-owned tracked path；
- 其他满足 Core 契约的策略。

Core 必须提供并强制执行：

- grant/revoke 的能力检查；
- owner、lease、SID/ACE 与路径记录；
- 只能撤销自身创建的授权；
- 撤权、取消和 worker 结束后的失效；
- 清理失败的 fail-closed 状态；
- 继承权限和并发变更的可审计结果；
- 不得越过调用方已有权限上限。

Core 不得把“只能使用 Host-owned temporary directory”作为不可替换的底层政策；该选择应由上层 Harness/部署配置决定。

## 5. 研究、Harness 与 RSI

旧的 A4 方案不构成 RSI。仅向 `docs/tasks/deepseek-a4/` 追加候选文档、限制输出长度、运行若干 evaluator 或记录无人值守循环，不能证明自我改进能力。

研究模块必须：

- 位于 Core 之外；
- 不改变 Core 的权限、设备动作、取消、急停、评估器、停止策略或成功标准；
- 不把研究 checkpoint、proposal、训练脚本或 provider 配置放入生产 Core；
- 明确标记合成、离线、诊断和未证明范围；
- 不把研究证据描述为生产自治、RSI 或安全证明。

任何真正的 RSI 实现都必须另行设计为隔离的上层流程，包括候选变更、隔离构建、独立 held-out 评估、接受/拒绝、回滚和可审查 PR；在此之前不得使用 RSI/A4 作为能力标签。

## 6. 由既有设计文档确定、无需重复裁决的事项

以下事项已经由项目文档确定，不应再次作为项目级选择题：

- feature matrix 必须从 Core/adapter 边界自然产生，不能把当前错误依赖图当作产品承诺；
- API 必须区分 stable、experimental 和 internal；
- 普通 CI 保持离线、合成和无真实 provider；
- 真实 Windows、浏览器、provider 验收属于独立受控验收；
- Transport 先实现共享取消、超时、帧上限、错误脱敏、fail-closed 和 no-replay 契约，再实现具体 provider；
- 研究证据不得替代产品质量、安全或真实环境验收。

## 7. Main 分支清理原则

Main 只保留：

- HyperReactor Core；
- Core 所需的适配器契约；
- 已验证的核心安全、正确性、可靠性与恢复修复；
- 必要的核心测试和发布文档。

以下内容不得继续污染 Main：

- Harness、A4、RSI、自我改进实现；
- DeepSeek/Harness 研究工具和证据；
- 模型训练、研究 checkpoint、诊断波次；
- coordination ledger 和纯治理实验；
- 与 Core 无关的临时实验和上层编排。

清理必须通过独立 cleanup 分支和 PR 完成。不得用盲目整段 revert 破坏后续核心 bug 修复；混合提交必须按文件和补丁拆分，保留核心修复、移除上层污染。

## 8. 当前工程待办

这些是执行任务，不是新的项目级决策：

1. 将 Browser、Transport、Model、Program、Device contract 从单一 kernel/Host 依赖中拆出；
2. 完成日志、审计、panel、模型输入的全链路脱敏；
3. 实现结构化 Effect receipt、错误码、missing/uncertain 归因和 no-replay；
4. 完成 Main 的 core-only cleanup PR；
5. 将 Harness/RSI/研究内容迁移到独立分支或独立上层模块；
6. 完成 Firefox Host→Windows Job 的受控验收或保持 typed refusal；
7. 完成 Debian/Node 20+ 浏览器集成环境证据；
8. 整理 recovery 测试族并保持 Core 边界；
9. 为 ACL 策略提供上层可注入接口；
10. 为架构文档增加实现一致性检查，防止局部 PR 违反 Core 分层。
