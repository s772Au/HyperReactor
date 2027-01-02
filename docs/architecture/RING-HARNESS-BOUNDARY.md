# Ring 与 HyperReactor Core 的边界（第一阶段）

状态：**第一阶段实施草案**（2027-01-02，基于 main `d6b5ce216933c5ee218c9c55b180aaa9c37dbdda`）。本文记录用户 AD-03 裁定、当前 Ring 耦合盘点、目标边界与分阶段剥离计划。**本 PR 只完成其中很小的一步，不代表 Ring 已离开 Core。**

## 1. 用户裁定（2027-01-02，AD-03）

- Ring 设计实质上是 **Harness 框架/规范层**，不属于 HyperReactor Core。先把 Ring 从 Trigger 及其他核心底层代码中剥离，再讨论档位处理。
- Ring 不只对触发大模型生效；其他神经网络、本地部署小模型、程序与（大）模型是同级的执行目标，也受 Ring 规范约束。它更偏规范/标准，后续可以量化。
- 默认回到用户原设计：**Ring2 使用宏、没有 Trigger 工具；Ring1 简易版 Trigger 工具；Ring0 完整 Trigger 定义**。此前“保持普通 Ring2 兼容默认”的建议不作为最终方向。
- 只有明确实验证明 Ring2 能承载更多非宏与 Tg 工具、Ring1 能在有限时间内使用更完整 Tg，才逐步加回快层能力。
- 在 Harness/上层为 Ring2 封装“简单基本 Trigger 工具”是待评估方向，尚未作为接口定死。

这些裁定与仓库现有 [`docs/architecture/DECISIONS.md`](DECISIONS.md) 的分层原则一致：Core 负责 Trigger/权限/生命周期/Effect/Budget/History/Checkpoint/Archive/Device/Browser/Transport/Model/Program 抽象契约；Harness、RSI、研究编排不得反向污染 `kernel` 或 Host。

## 2. 当前 Ring 耦合盘点（静态，基线 d6b5ce2）

以下计数只是定位用静态快照（含注释/测试），说明剥离范围，不是运行时依赖证明：

| 范围 | 计数 |
| --- | --- |
| `kernel/src` 中单词 `Ring` | 465 处 / 47 个文件 |
| `kernel/src` 中 `Ring::` | 182 处 / 39 个文件 |
| `kernel/src` 中 `identity.ring` | 27 处 / 7 个文件 |
| `kernel/tests` 中 `Ring::` | 1,532 处 / 178 个文件 |
| `kernel/tests` JSON `"ring"` 键 | 74 处 / 35 个文件 |
| `kernel/tests` JSON `"execution"` / `"management"` | 14 / 4 处 |

按职责分类的主要耦合：

1. **身份与配置契约**：`contract/config.rs` 的 `Ring` 枚举、`Identity.ring`、`ExecutionMode`（位于 `host/config.rs`）、HostConfig 的 `triggers[].ring` / `execution` / `management`；`contract/field.rs`、`validate.rs`、`docgen.rs`、`compat.rs` 及 `docs/CONTRACT.md`、`docs/CONFIG.md`、`docs/ARCHITECTURE.md`、`docs/RINGS.md`。
2. **核心运行时**：`kernel/src/lib.rs` 独立运行的 `Ring` 枚举与 `may_manage`、`Turn.ring`、`Kernel::ring`、Slot 状态；`prompt.rs` 将 Ring 映射为 `TgGrammar` 与搜索/工具菜单；`host/config.rs` 将 Ring 解析成 `PlannedTrigger.ring`；`host/mod.rs` 注册与恢复。
3. **权限与管理方向**：`contract/perm.rs` 的 `RingDirection`、`ring_rank`、`may_manage`、`may_create`、`Rings` trait；`contract/manage.rs` 的 `require_ring_management`、`scope_allows`、`new/copy/reincarnate` 的 Ring 上限与 `identity.ring` 写入、`list/get` 的 `ring` 字段；`harness.rs` 中的路线检查、锚点/历史节点 Ring 限制、`Harness::exposure` 等。
4. **工具/语法暴露与纯宏档**：`contract/tg.rs` 的 Exposure；`harness.rs` 的 `for_ring/complete`、错误码与 schema；`prompt.rs` 的 `TgGrammar`、`advanced_tg`、`macro_only`、`set_macro_only/set_macro_selector_ops/enable_management/macro_selector/management_enabled`；`host/config.rs` 对 `execution`/`management` 的 Ring 2/Ring 1 校验；`host/mod.rs` 应用这些档位；`host/macro_host.rs` 的视图检查。
5. **宏与审批**：`macros/mod.rs` 的 `RingNotAllowed`、`principal_of`；`macros/grant.rs` 的 `RingDirection` 与授权方向；`macros/registry.rs` 的发布者 Ring 与高风险 Ring 0 审批。
6. **历史、归档与观测**：`history.rs` 的 `RoundRef`/节点 `ring: Option<Ring>`、序列化编码与按 Ring 的 ACL 排序；`archive_host.rs`/`archive_host/model.rs` 的 principal Ring；`browser.rs`、`bin/hr-host.rs` 等调用面。
7. **测试与文档**：约 178 个测试文件直接写 `Ring::...`；`docs/RINGS.md`、`docs/CONTRACT.md`、`docs/KERNEL.md`、`docs/MACROS.md`、`docs/HOST*.md` 等描述当前 Ring 档位行为。

通用能力与 Ring 无关、后续不得误删：通用 Trigger/Turn 调度与生命周期、`Rights`/grant/revoke/cascade/提交点复查、动作与 Effect receipt、no-replay、有效年龄/场景身份、attend/estop、通用 `tg` 语法解析与权限检查、`target.kind=macro` 直接调度与 MacroRunner、核心编码/预卷/捕获/权限（如 `Rights::VIEW`）等。

## 3. 目标边界

- **Core（`kernel`）** 只认通用原语：Trigger、Turn、grant 与权限、生命周期、Effect 边界、通用的命令暴露策略（由调用方传入）、通用工具/输入/输出契约、历史/归档权限检查（由 grant/ACL 决定）。Core 的类型与校验不再包含或计算 Ring 等级及其暴露策略。
- **Harness（上层，不属于 Core）** 拥有 Ring 规范与策略：Ring 的职责定义、档位到 grant/工具/语法/权限方向的映射、默认值、实验晋级/回退规则；它可以只调用 Core 的公开 API，Core 不反向依赖 Harness。
- **执行目标同级**：LLM、其他神经网络、本地小模型、程序都走同一 Core 机制；Ring 是 Harness 规范对所有目标的同层约束，不按“是否大模型触发”分叉。
- **默认与演进**：用户原设计（Ring2 纯宏无 Trigger 工具、Ring1 简版、Ring0 完整）由 Harness 层拥有；Core 的默认不应偷偷保留“普通 Ring2”作为最终政策。具体默认切换在 Harness 层具备迁移/实验验证后再进行（见 §4 Phase 4）。

## 4. 分阶段剥离计划

### Phase 0（本 PR）：先切开命令暴露这一条依赖

- `contract/tg.rs` 不再导入/使用 `Ring`。`Exposure` 改为 **agent-neutral** 的 `ExposureProfile`（`RenewalOnly` / `ManagedSubset` / `Full`）+ 控制面提供的诊断 `label`；解析器只用 `is_renewal_only()`、`allows(op)`、`label()`。
- Ring → Exposure 的映射（`Exposure::for_ring`、`Exposure::complete`）移到 Host-side control plane 的 `kernel/src/harness.rs`；标签保持 `system/supervisor/reactor`，所以既有错误信息与测试行为不变。
- `contract/manage.rs` 的错误文本改用 `Exposure::label()`；`prompt.rs` 构造 managed schema 时直接使用 `Exposure::managed_subset()`。
- 错误码 `ErrorCode::Ring` 的稳定 wire spelling `ring` 暂时保留（兼容性）；改名/结构化迁移放在后续阶段。
- 新增测试证明通用档案不由 Ring 构造。

本 PR **没有**改变：`identity.ring`/HostConfig 字段、`execution`/`management` 默认、权限方向、`Ring` 运行时类型、纯宏/selector 档、宏发布审批、历史/归档 ACL、浏览器/CLI；默认档也未迁移。

### Phase 1：把工具/语法与档位策略收敛到 Harness

- `prompt.rs` 不再根据 `slot.ring` 推导 `TgGrammar`/搜索/菜单；由 Harness 传入显式策略。
- 把 `execution`、`management`、`macro_only`/`macro_selector` 的校验/应用与 `set_macro_only`/`enable_management` 的 Ring 条件移出 Core；纯宏行为由 Harness 提供的通用菜单/意图收窄配置表达，或明确保留为 Core 的通用 policy primitives（不含 Ring 名）。
- 公开文档标注“当前实现”与“Harness 设计目标”的差别；不在本阶段默默把默认切到纯宏。

### Phase 2：权限方向与身份字段离开 Trigger 契约

- 从 `TriggerConfig.identity` 移除 `ring`（以及 HostConfig 的 `triggers[].ring`）；`Turn`/Slot/Kernel 不再携带 Ring 类型。
- `tg` reducer（`contract/manage.rs`）、`contract/perm.rs` 的 RingDirection、`may_manage`/`may_create`、`scope_allows`、创建/复制/换代与 `list/get` 的 Ring 展示，改为调用 Harness 提供的通用授权策略或直接依赖显式 grant；Harness 负责按 Ring 不发放越权 grant。
- 这会影响公开 JSON 契约、存档/恢复格式、`new/copy/reincarnate` 语义及数百个测试；需要兼容/版本方案与 owner 审核，不能与本节其余阶段混在一个提交。

### Phase 3：历史、归档、宏与观测

- 历史节点/追赶分支的 Ring 来源、归档 principal Ring、宏发布/高风险审批的 Ring 条件、浏览器与 CLI 中的 Ring 菜单，改由 Harness 策略或通用 ACL/审批列表表达。
- 保留并验证：权限撤销/级联、当前 head 复查、场景/年龄、急停、不重放不确定 Effect。

### Phase 4：默认与晋级（Harness 层）

- 在 Harness 层实现用户原设计默认（Ring2 纯宏、Ring1 简版、Ring0 完整），并确保 LLM/其他网络/本地模型/程序同级适用。
- 任何“加回快层非宏/Tg 能力”必须有显式实验结果和可回退机制；Core 不内嵌该演进逻辑。

## 5. 兼容与迁移原则

- 先移除 Core 对 Ring 的“计算依赖”，再移除公共字段；避免仅重命名 `Ring` 为另一个等级枚举而继续把政策留在核心。
- 公开契约字段的移除属于破坏性变更：必须给出 JSON/checkpoint/archive 迁移与回滚方案，并保留旧字段可解析的过渡期（或明确不做兼容，由 owner 决定）。
- 错误码、checkpoint 枚举字符串（如 `tg_grammar` 的 `ring_default`）在过渡期保持稳定；存储格式迁移单独评审。
- 不在本 PR 中宣称 Ring 已离开 Core，不在本 PR 中改 GitHub 设置、合并 PR 或迁移组织。

## 6. 未决问题（需 owner/lead 决定）

1. `tg` 管理语言是 Core 的公共原语还是也应完全属于 Harness？本 PR 暂按 Core 解析器 + Harness 策略处理。
2. 移除 `identity.ring` 的兼容策略：直接破坏旧 JSON，还是保留旧字段过渡 + 迁移器？
3. 权限方向（Ring 0/1/2 不再在 Core 中检查）是否只靠 Harness 不发放越权 grant 就足够？是否需要一个 Core 可调用的通用 policy trait？
4. 纯宏/`macro_selector` 的最终形态；Ring2 简单基础 Trigger 工具（用户待评估方向）由 Harness 哪一层实现。
5. 是否同步清理公开文档中的 Ring 设计目标表述（`docs/RINGS.md` 等），以及何时切换默认。

## 7. 验证

本 PR 的静态与测试验证结果记录在 PR 描述及 `HR-design-recovery-20270102/implementation/AD03-IMPLEMENTATION-REPORT.md`；基线构建可离线完成。本文档本身不声称未运行的测试已通过。
