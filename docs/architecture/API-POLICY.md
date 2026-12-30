# 公开 API 与兼容政策（草案，待 D-03 决策）

状态：2026-12-31 草案，作为协作 Issue [#493](https://github.com/s772Au/HyperReactor/issues/493) 中 D-03（公开 API 的稳定/实验/内部边界、semver 与兼容/弃用政策）的讨论输入，**不是已生效承诺**。在架构负责人/维护者明确 D-03 前，本文件不授权改变任何公开项可见性、签名、serde 形状、错误文案、默认值、feature/平台门控、授权或持久化行为；这些变化仍需单独 PR、证据与独立复核。

输入与基线：`docs/architecture/BASELINE.md` §4 的公开面初判（固定基线 `42158a9`，2026-12-30 快照；计数不随当前树自动更新）、`docs/architecture/PHASE2-ROADMAP.md` §0/§2/§6 与 `docs/architecture/MODULE-BOUNDARIES.md` 的边界审计。本文件只处理“公开面与兼容规则”，重构/拆分候选仍以模块边界清单为准。

## 1. 当前事实（基线快照）

- crate `hyperreactor-kernel`：`version = "0.1.0"`、`edition = "2024"`、`publish = false`，默认 features 为 `browser-host` + `ureq`，可选 `sqlite`/`ureq`/`browser-host`；`isolation`/`managed` 等依赖 Windows 条件编译。
- 基线 `42158a9` 的公开面：45 个 `pub mod`、0 条根级 `pub use`；lib.rs 根公开类型 7 个；模块内 `pub fn` 2,445、`pub struct` 693、`pub enum` 298、`pub const` 223、`pub use` 60、`pub trait` 22，另有 `pub(crate)` 523 处。`#[doc(hidden)]` 仅少量用于隐藏实现项。
- `docs/architecture/BASELINE.md` §4 已给出三层初判（主契约/稳定候选、受控启用/实验候选、内部实现但被 pub 暴露），并明确当前没有独立 semver/API 稳定性规范；`docs/architecture/PHASE2-ROADMAP.md` §6 要求先写本文件记录分级、版本迁移、弃用周期、贡献者入口与兼容测试要求，再逐项收敛可见性。
- 已知限制：CI 当前以 `--all-features` 为主，`--no-default-features --all-targets`、sqlite-only all-targets、ureq-only all-targets 存在既有失败（以 BASELINE §5 与 D-02 为准）；`docs/CONFIG.md` 与 `docs/TESTING.md` 对支持组合的表述尚未统一；Windows x64 与 Debian x86-64 验证另有缺口（Issue #481）。

## 2. 稳定级别（建议，待确认）

每个公开项（不是整个模块）应有一个级别；模块可以含多个级别。级别说明写在项文档或本文件的模块清单中，PR 描述需声明新增/修改项的级别。

| 级别 | 含义 | 包含（BASELINE §4 初判，需维护者确认） | 兼容要求（建议） |
|---|---|---|---|
| 稳定候选（stable-candidate） | 已有专门文档、被 CI 执行的主要测试覆盖、作为外部嵌入/协议主路径 | `lib::{Kernel, Ring, Handle, Turn, Rights, Decision, Outcome}`；`host::{Host, HostConfig, Clock, ManualClock}`；`harness::Harness`；`contract::{TriggerConfig, TriggerState}`；`adapter::Device`；`transport::{ModelTransport, ModelRequest, TransportEvent}`；`obs::{ObsEvent, Projection}` | 保持路径、名称、字段、serde 形状/别名/默认值、错误语义、时钟/调度/授权语义；破坏性改动需先决策、提供迁移与兼容测试。当前只是候选，不构成 semver 承诺。 |
| 受控启用/实验（controlled） | 需显式启用或受 feature/平台门控；语义可能仍调整，但路径与权限边界必须明确 | `operator`；`executor`；`browser`（feature `browser-host`）；`history`/`sql_source`（feature `sqlite`）；`resident`（feature `ureq`）；`isolation`/`managed`（Windows）；`native`；`voice` | 仍需在变更说明中标注实验状态、所需 feature/平台与失败方式；不得默认启用、放松 Untrusted 拒绝或静默降级；安全/授权/持久化/脱敏行为变化必须独立复核。 |
| 内部（internal） | 仅为 crate 内、集成测试、示例或 CLI 暴露，不应作为外部稳定契约 | `testing` 及其测试设施；`host::testing.rs` 中的模拟/脚手架；`#[doc(hidden)]` 项；大量仅被 crate/测试/示例/CLI 引用的 `pub fn`/辅助类型（如 assembly/preroll 的部分公开助手） | 可以收敛为 `pub(crate)`/`#[doc(hidden)]` 或调整，但必须先完成调用方清点、保持现有 CLI/测试可用并提供替代；不得以“内部”为由绕过兼容性复核。 |

说明：`docs/architecture/BASELINE.md` §4 的清单是起点；`testing` 中的 `RecordingDevice` 等被生产 CLI 与 operator 模式直接使用（见 `MODULE-BOUNDARIES.md` §3.2 与 `PHASE2-ROADMAP.md` §2/P1-1），不能整体门控或删除，必须等 D-02 决定可选 feature 与 CLI 路径。

## 3. 版本与兼容性（建议，待 D-03 明确是否承诺 semver）

### 3.1 版本线

- 当前 `publish = false` 且版本 `0.1.0`。建议在 D-03 确认前不宣称对外 semver 承诺；若确认采用：
  - `0.x` 期间以“稳定候选”为受保护集合：不破坏其公共路径、serde/协议形状与安全语义；确需破坏时提升 minor，并在 PR 与发布说明写明迁移步骤；
  - `1.0` 以后按常规 semver：破坏性改动提升 major；新增可选/附加能力提升 minor；修复提升 patch；
  - 预发布/实验模块的变更仍遵守安全与数据格式迁移要求，不能以“0.x/实验”为由静默改变授权、拒绝或已落盘格式。
- 版本提升与文档更新应同 PR 完成；不得只改版本号掩盖破坏性变化。

### 3.2 什么算破坏性变化

以下任一变化至少按破坏性处理（稳定候选需决策与迁移，实验/内部需明确调用方影响）：

1. 删除/重命名公开路径、模块、类型、函数、常量、trait 或其可见性收紧（含把 `pub` 改为 `pub(crate)` 导致现有调用方无法导入）；
2. 函数签名、泛型约束、返回类型、错误类型或 `Result` 形状变化；
3. 配置/协议 JSON 的字段名、嵌套结构、别名、默认值、`deny_unknown_fields` 行为或校验接受集合变化；
4. 会回传给模型/CLI/面板的错误文案、事件名、字段名、顺序或计数语义变化；
5. 时钟、计时、重试、优先级、取消、队列边界或默认策略变化；
6. 授权/拒绝、来源分类、脱敏、隔离、持久化/checkpoint/archive 格式或恢复分类变化；
7. 新增枚举变体（对下游穷尽匹配可能破坏）或 trait 必选方法；
8. feature/平台要求收紧（如原本默认可用变为必须启 feature，或新增平台限制）。

新增项若非破坏性，应保持旧路径可用并补测试；纯内部移动应通过父模块 `pub use`/`pub(crate) use` 保持既有公开路径、序列化、错误文案与计时语义不变（参考既有边界提取 PR 的做法）。

### 3.3 迁移手段

- 纯移动/拆分：保留旧路径再导出，新增模块仅作为实现细节；
- 字段/配置改名：保留 serde `alias` 与旧名称读取，测试旧/新名称 round-trip，按弃用流程移除；
- 事件/响应扩展：优先新增字段并保持旧字段语义；消费方需要的前缀/追加兼容行为由测试固定；
- 行为修复：在 PR 中列出可观察变化、失败/拒绝条件与回滚方式；安全类变化单独复核。

## 4. 弃用与移除流程（建议，待确认周期）

1. **先声明**：对可见项加 `#[deprecated(note = "...")]`（若可行）并在项文档/相关 docs 中标明替代项、迁移步骤与起始版本；PR 描述写“弃用”而非“修复/重构”。
2. **保留兼容窗口**：至少经过一个稳定的发布/合入周期仍可用（若 D-03 决定 semver 周期，则按约定 minor 数执行；安全漏洞例外需独立安全复核并记录）；窗口内不得半删除或静默改变行为。
3. **测试**：增加“旧路径仍可用/旧字段仍可读/新替代可用”的兼容测试；对配置字段做双读与新写 round-trip；对公开路径做编译级导入测试。
4. **移除**：兼容窗口结束且调用方清点完成后，单独 PR 移除；迁移说明与删除同步，回滚为单提交 revert。
5. **不做**：不无预告批量收缩可见性、不批量替换公开类型、不在无关 PR 顺带删公开项。

## 5. Feature、平台与文档要求

- 新增/修改公开项必须声明所需 feature（stable/default、`sqlite`、`ureq`、`browser-host`、`cfg(windows)` 等）与平台前提；未声明即按当前默认 feature 口径审查。
- 不得静默改变默认 features；feature 组合的受支持矩阵以 D-02 决策与 `docs/TESTING.md`/`docs/CONFIG.md` 统一后的结论为准。已知 `--no-default-features --all-targets` 等既有失败不得伪装成新通过。
- 配置字段：若属于 `FIELDS`/`docs/CONFIG.md`/`contract_doc` 的公开形状，需同步文档/表并跑 `contract_doc` 等对应检查；不得只改代码不改文档。
- 外部行为/协议：`docs/HOST-LLM.md`、`docs/TRANSPORT.md`、`docs/CONFIG.md`、`docs/VOICE.md`、`docs/MACROS.md`、`docs/ACTIVE-VISION.md` 等对应文档需同步更新；新增能力需注明真实环境/供应商验证另需授权（不调用付费接口）。
- Windows-only/Linux/Windows x64 差异必须显式记录，不得由单一平台结果推断其他平台（见 Issue #481 与 BASELINE §5）。

## 6. 贡献者入口与 PR 检查清单

新增或修改 `pub` 项的 PR，除仓库通用模板外逐项核对：

1. **级别**：在 PR 描述写明 stable-candidate / controlled / internal；新公开项默认不从 internal 升级为稳定候选，需单独理由与文档。
2. **调用方清点**：`rg` 检查 `hyperreactor_kernel::`、测试、示例、`bin/hr-host.rs`、文档与 `docs/` 的引用；若只被 crate 内使用，优先 `pub(crate)` 或私有。
3. **路径兼容**：移动/拆分时保留旧公开路径再导出；不改既有模块路径、类型名、trait 实现可见性或 serde 名称。
4. **兼容测试**：至少覆盖旧路径导入、典型/边界输入、错误文案、serde 字段/默认值（涉及配置/协议时）；安全/授权/恢复/取消变化另加拒绝与回归测试；测试只使用本地合成输入与离线依赖。
5. **文档**：更新对应 `docs/*.md` 或 `FIELDS`/contract 文档；边界变化同步 `docs/architecture/` 的基线/矩阵/模块说明（仅在其未被占用时）。
6. **验证**：按改动范围离线运行相关测试目标与 `cargo check --offline --locked --all-features --all-targets --manifest-path kernel/Cargo.toml`；在 PR 写明基线 SHA、实际命令、结果与未验证平台/feature；`git diff --check` 与 rustfmt（至少新增/修改行）无差异。
7. **不越界**：不同时修改 `package.json`/CI workflow（除非任务明确授权且无占用冲突）；不修改他人开放 PR 占用文件；不以 API 整理为名改行为、时钟或安全策略。
8. **复核**：安全/授权/持久化/脱敏/外部协议变更需独立复核；纯内部移动需证明无行为/格式/计时变化。

## 7. 渐进收敛可见性（建议顺序，执行以 D-03/D-02 决策为前提）

1. **先补证据**：在不改可见性的前提下，补充本文件的分模块清单或基线脚本输出，标出每个公开项的外部引用者（crate 外、测试、示例、CLI、文档）与级别候选。
2. **再收内部项**：对确认无 crate 外引用且不属于稳定候选的项，逐模块、小 PR 改为 `pub(crate)` 或 `#[doc(hidden)]`；保留测试/示例/CLI 所需入口，不整体门控 `testing`/`RecordingDevice`（等 D-02）。
3. **稳定候选冻结**：维护者确认名单后，冻结路径/形状与错误语义；之后变更走弃用/版本流程。
4. **实验项说明**：为受 feature/平台门控的模块补稳定级别和失败方式说明；真实环境验收另列授权与证据。
5. **兼容测试入口**：若未来需要新增公共 API 编译/兼容测试目标，先完成占用冲突核对；包配置与测试执行列表调整属独立改动，本文件不要求立即修改 `package.json`/CI。

## 8. 待 D-03 决策的开放问题

以下问题由维护者/架构负责人决定；本草案仅提供选项，不替决策：

1. 是否对外承诺 semver（以及从 `0.1.0`/`0.x` 开始的具体规则）？还是仅维护“稳定候选”名单而不作版本承诺？
2. `0.x` 期间对稳定候选的破坏性变更是否允许提升 minor + 迁移说明，还是要求完全避免？
3. “稳定候选”名单是否采用 BASELINE §4 初判？其中 `testing`/`host::testing`/assembly 与 preroll 的公开助手类型应归为 internal 还是 controlled？
4. 弃用窗口的精确长度（合入周期数、minor 版本数或固定日期）以及配置/serde 旧字段保留多久？
5. feature 与平台支持矩阵（D-02）确定后，哪些 feature 组合属于受支持承诺、哪些只承诺编译/不承诺测试？
6. 是否为公共 API 兼容性单独建立测试目标或脚本（以及谁维护）？在此之前是否接受以本文件清单 + 现有测试目标作为审查依据？

## 9. 变更与回滚

本文件为纯文档草案：不改生产代码、配置、公开可见性、序列化、计时或安全策略；如需撤回，直接删除本文件即可（无数据/格式迁移）。后续政策定稿应由 D-03 决策记录与单独 PR 更新本文件，并保留决策链接与基线 SHA。
