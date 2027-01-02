# HyperReactor 架构决策记录

状态：经用户 2027-01-02 逐项复核确认、并于 2027-01-03 按最新结构/层级口径修订的架构决策记录；**不是整份执行基线**。本记录只把用户逐项确认或接受的判断作为已确认内容；标为“方向”“候选”“待后续设计/验证”“未决”的内容，不构成已实现声明、强制要求或执行命令。
记录日期：2027-01-02；结构口径更新：2027-01-03
基线：`main`（以提交历史与当前架构文档为准）

> 记录说明：本文件初版由 AI 根据简要谈话生成并上传，只有部分内容来自用户要求；其中混入了未经逐项核对的错误主张（包括超出用户本意的 Main 清理结论）。本稿是用户逐项复核后的重写，取代初版；初版历史保留在 Git 中，不再作为决策依据。本文不引用与本次重写无关的文档。

**术语说明**：本记录中的 **Kernel** 指 HyperReactor 的**低层运行时**（不是操作系统内核；OS 的内存管理、进程调度、设备驱动和系统安全仍属宿主系统）；**Harness** 指其上层封装/工具层。当前仓库没有名为 `Core/` 的目录；此前文档中的“Core”在本记录统一改称 Kernel。仓库结构迁移是另行计划的后续工作，本记录不声称迁移已完成。

**用词说明**：**已确认** = 用户逐项同意或接受；**方向** = 用户接受方向，但最终设计或实现尚未确定；**候选 / 待后续设计 / 未决** = 尚未定稿，不具强制力，也不表示已经实现。

## 1. 分层与边界

### 1.1 Kernel 边界与依赖方向

- **已确认**：Kernel = HR 低层运行时；**Trigger 与 Target 属于 Kernel 底层基础**。上层依赖 Kernel；Kernel 不依赖上层，也不直接依赖或内嵌 Harness、SIC/SICE、SuperAgent、Ring、研究、RSI 等上层语义。
- **已确认**：上层所有工具（例如 `tg`、`fs`/`rb`、Keep/Delete/Edit 等）都是**经 Trigger + Target 实现的 Harness 封装**，不是 Kernel 原语；“Trigger is all you need”的底层含义是 Trigger 位于 Kernel 底层、上层工具基于它实现，而不是把工具塞进 Kernel。
- **已确认**：Context 的存储与拼装等低层必备工作属于 Kernel 职责（`kernel/src/context`，含 `assembly`）；**CachePoint 归 Harness**（`harness/context/cache_point`），是基于 Kernel Context 的更高层工作；Keep/Delete/Edit、压缩/摘要/Context Edit、SIC/SICE 类上下文编辑能力、Ring、SIC/SICE、SuperAgent 等均属 Harness。
- **已确认**：`adapter` 归 `kernel/src/adapter`，适配具体 browser、desktop、provider、OS、weights 对象以及 API 格式等；上层策略不得改变 Kernel 的安全上限。
- **已确认原则**：Kernel 边界与 Main 内容分离；Kernel 不依赖上层，并不推出 Main 只保留 Kernel 或批量清理 Main。
- **候选，待后续逐项设计**：Kernel 内更具体的设计原语（如 Turn、权限、Effect receipt、预算/并发等）与最终接口尚未定稿；本记录不把这些候选清单写成终局契约。

### 1.2 Adapter 与具体实现

- **已确认**：`adapter` 位于 `kernel/src/adapter`（具体子域将在迁移中细分，包括 browser、desktop、provider、OS、weights、API 格式适配等）；不再沿用“adapter 必须放在 Core 外”的旧表述。上层不得借 adapter 或策略绕过 Kernel 安全上限。
- **方向，待迁移设计确认**：SQLite 持久化、图像编解码等具体实现的归属与边界，随 Kernel 重新定义和 2027-01-03 仓库结构方向重新审阅；本记录不预设它们一定在 Kernel 内或 Kernel 外，具体由后续结构/迁移设计决定并保留通用契约与安全/性能要求。
- **待设计**：adapter 子域划分、迁移路径、契约与验证计划留待后续结构设计；本记录不声称已经迁移或完成。

## 2. 脱敏与外发数据

- **已确认的安全原则**：所有相关外发出口（JSONL observation 日志、持久审计日志、panel raw 数据出口、生产 Host 组装的模型输入、错误文本与调试输出及回执等）须经脱敏、最小化或访问约束。Kernel 与上层/adapter 各自负责自己的出口，并共用可配置的脱敏契约/策略接口。
- **已确认**：敏感检测与脱敏方式**尚未确认和实现**。当前实现应作为可配置接口，便于后续接入和分工协作；具体规则、方法、覆盖范围与验证仍待确认，不能声称已完成。
- **已确认**：模式匹配只承诺凭据/敏感模式（如 API key、Bearer/JWT、cookie、私钥、密码、URL 凭据等）及明确定义的规则，不能描述为通用 PII 识别；姓名、地址、病历等未承诺自动识别。
- **后续安全工程与验证项**：具体规则与实现（包括 JSON 字段递归脱敏、URL 凭据和敏感参数脱敏、密码框写入拒绝、敏感 payload 确认/拒绝规则等）需逐项核对现状并验证；本记录不将其列为已完成。

## 3. Effect 执行与 receipt

- **已确认方向**：Effect receipt 属于 Kernel 通用执行协议的一部分，不属于 Harness、RSI 或上层专属；具体字段、状态、接口与实现留待后续专门设计。
- **当前部分实现**：已有 `effect_id`/`call_id` 关联、设备桥 applied/rejected/uncertain 结果、`EffectLedger` 计数、程序 `EffectReceipt`、未下发拒绝补记与重启不重放等分散机制；统一逐 effect 的结构化 receipt、完整字段与统一接口、abort 逐条列表仍然缺失。
- **已确认安全不变量**：`uncertain` 不得自动重放；物理 effect 与 round/receipt 的关联不得依赖时间戳或事件顺序猜测；round abort 必须能完整列账（目标，统一实现尚待完成）；`uncertain` 只能作为事实输入，不得触发自动重放。
- **待后续专门设计**：统一逐 effect 的 receipt 结构、字段（初版提到的 effect_id/round_id/call_id/操作类型/参数摘要/时间/状态/结果或错误码等仅为候选）、状态词表、abort 列表，以及更高效、简单、严谨的执行与反馈逻辑。
- **边界**：A2A 送达回执、SIC 采用回执、Provider 缓存命中回执等上层回执，不得混入 Kernel 的 Effect receipt。

## 4. ACL 与隔离策略

- **已确认方向**：具体隔离、目录和 ACL 策略及平台机制（包括 Windows 的 SID/ACE、AppContainer 等）的实现归 `kernel/src/adapter` 的 OS 子域等 adapter，具体策略/部署选择由 Harness 或上层决定；Kernel 不写死单一产品策略（例如只允许 Host-owned temporary directory）。
- **已确认的 Kernel 通用安全不变量方向**：授权/撤权能力检查；不越过调用方已有权限上限；只能撤销自身创建的授权；撤权、取消和 worker 结束后的失效；清理失败的 fail-closed；继承权限与并发变更的可审计结果。当前实现与未验证项需逐项核对，不视为已全部实现。
- **已确认**：Context/History ACL 与 OS/程序隔离 ACL 是两套不同的机制，不混为一套。
- **未决/待核对**：平台隔离机制在 adapter 内的具体划分、上层可注入接口、真实验证（含 AppContainer 等）逐条核对；不把文档中的要求当成代码已有证据。

## 5. 研究、Harness 与 RSI

- **已确认**：研究模块必须在 Kernel 之外，不得反向依赖或污染 Kernel；研究可以保留在公开仓库中作为上层/研究材料，但不进入 Kernel；这并不推出对 Main 的批量清理。
- **已确认**：研究不得改变 Kernel 的权限、设备动作、取消、急停、评估器、停止策略或成功标准。
- **已确认**：应明确标注合成、离线、诊断和未证明范围；研究证据不得描述为生产自治、RSI 或安全证明，不得把 A4/RSI 当作已实现能力标签。
- **已确认方向**：真正的 RSI 必须另行设计为隔离的上层流程，包含候选变更、隔离构建、独立 held-out 评估、接受/拒绝、回滚和可审查 PR；这是未来设计门槛，不是当前承诺或已实现能力。

## 6. 已确认原则

以下六条经逐项复核确认，作为原则成立，不因初版自称“无需重复裁决”而成立：

- Feature matrix 必须从 Kernel/adapter 边界自然产生，不能把当前错误依赖图当成产品承诺。
- API 必须区分 stable、experimental 和 internal。
- 普通 CI 保持离线、合成和无真实 provider。
- 真实 Windows、浏览器、provider 验收属于独立受控验收。
- Transport 先实现共享取消、超时、帧上限、错误脱敏、fail-closed 和 no-replay 契约，再实现具体 provider。
- 研究证据不得替代产品质量、安全或真实环境验收。

## 7. Main 与清理

- **不采纳**“Main 只保留 Kernel/Core”，也不采纳初版中把 Harness、研究、训练、治理实验等批量移出 Main 的主张。
- **已确认**：Kernel 边界与 Main 内容分离；Kernel 不依赖或内嵌上层；Harness、研究等上层模块可以位于公开仓库，但须在 Kernel 之外；上层模块的拆分或迁移另案决定，不自动迁出或清理。
- **保留但另核批准**：用户此前唯一提出的 A4/RSI 清理目标；具体清单、范围和是否实施需另行核对并经用户批准，不扩展到其他内容。
- 若实施清理：使用独立分支和 PR，按文件拆分混合提交；不得用盲目整段 revert 破坏后续核心修复。
- 已另行决定的文档归档或移除另案执行，不由此条推广。

## 8. 候选工程事项

以下均为候选方向或可选择的工作项，不是自动执行任务，也不是硬性要求；是否推进、优先级、设计与验收另行决定。

- 将 Browser、Transport、Model、Program、Device contract 从单一 kernel/Host 依赖中拆出：候选方向。
- 全链路脱敏：按第 2 节方向，先作为可配置接口；具体检测与脱敏方式尚未确认和实现，不属强制任务。
- 结构化 Effect receipt、错误码、missing/uncertain 归因和 no-replay：候选，见第 3 节；统一接口待后续专门设计。
- Firefox Host→Windows Job 的受控验收，或保持 typed refusal：候选验证项。
- Debian/Node 20+ 浏览器集成环境证据：候选验证项。
- Recovery 测试族整理并保持 Kernel 边界：候选轻量工程事项。
- ACL 策略的上层可注入接口：候选方向，见第 4 节。
- 架构一致性检查：仅作为候选的轻量自动检查，防止局部 PR 违反 Kernel 分层；不建立官僚化强制流程。
- 上层模块边界与按需分离/迁移：Kernel 不依赖上层为已确认方向；具体拆分或迁移另案决定，不自动迁出或清理。

## 9. 待后续决定 / 未决

- Kernel 设计原语与最终接口：后续专门逐项讨论；Turn、权限、Effect receipt、预算/并发等具体职责与最终接口不预设，现有候选不构成定稿。
- SQLite 持久化与图像编解码等具体实现的归属边界、契约、迁移与验证，待后续结构/迁移设计确认。
- `Turn.ring`、`CachePoint.origin` 等 provenance/Ring 策略、History provenance、`Target` 命名与非 LLM 覆盖等耦合清理；需与 Ring 归 Harness 的分层及上层接口讨论协调。
- 敏感检测与脱敏的具体规则、方法、覆盖清单和实现（当前未确认/未实现；可配置接口）。
- Effect receipt 的统一结构、字段、状态、接口与 abort 逐条列表，以及更高效、简单、严谨的执行与反馈逻辑。
- ACL/隔离平台机制在 kernel/src/adapter 内的划分、上层可注入接口与真实验证；Context ACL 与 OS ACL 的边界核对。
- 真正的 RSI 与 A4 相关的上层设计、A4/RSI 清理清单及是否实施（需另核并经用户批准）。
- 上层 Harness、SIC/SICE、SuperAgent、Ring 接口与 Kernel 通用契约的进一步边界、实现与迁移安排。
- 仓库结构迁移（Kernel/Context/Adapter、Harness/Context/CachePoint、weights 等）与 Git LFS/外置存储方案；见第 10 节与后续迁移计划。

## 10. 仓库结构（2027-01-03 已确认方向，迁移另行执行）

- 顶层以 `docs/`、`tests/`、`harness/`、`kernel/`、`weights/` 及 `.github/`、AGENTS/README 等必备项为方向；`research/`、`tools/`、`scripts/` 不再占顶层（实验放 tests，工具层放 harness，脚本按用途拆分）；暂无迁移执行记录。
- `kernel/src`：`trigger`（input/output/condition/permission/target/runtime 等）、`context`（store/assembly/prompt 等，其中 assembly 位于 `kernel/src/context/assembly/`）、`adapter`（browser/desktop/provider/OS/weights/API 格式等）。
- `harness`：`context`（含 `context/cache_point`）、`tools`、`ring`、`sa`、`ui` 平级；不单列 `sic/`，SIC/SICE 的能力融入 Harness 相应使用处。上层工具通过 Trigger+Target 实现。
- 顶层 `weights/` 为用户确认的权重目录；现有 `.pt` 权重/checkpoint 改用 Git LFS 或外置存储，具体方案由后续迁移计划确认；尚未迁移。
- 仓库结构迁移另按计划分批次执行，需处理 Cargo/workspace、测试布局、引用/链接与兼容期；本记录不声称已迁移。

本记录只确认上述逐项内容，不声称代码已实现、测试已通过或某个 PR 已合并；后续设计、实现、迁移、清理和验证均需另行决定并保留真实证据。
