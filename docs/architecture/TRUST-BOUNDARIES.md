# 信任边界与安全契约（第二阶段威胁模型）

**ADR**：ADR-0001（同文件记录）  
**状态**：Accepted（文档基线；无生产代码、既有文档或运行时行为变更）  
**日期**：2026-12-30  
**基线**：`1cdec06b876570e4f2e3e31ef3594b4859ad9a7b`（开工时 fetch 核对的 `origin/main`，与本文档同树；当时 44 个开放 PR）  
**上游漂移**：写作/提交/复核期间 `origin/main` 前进：#478（`42158a9`，恢复回归 86→87）、#482（`3a7eeb6`，新增宿主原始模型文本回传路径 `Host::deliver_with_model_text`/`ModelTextReceipt`；仍是不可信模型输出、无授权能力；无模式脱敏；已纳入 §1.3、§3.4、T07）、#483（`e64a8c7`，恢复回归→88）、#487（`7707610`，恢复回归→89）、#488（`e1697f7`，host 正式音频请求只绑定所选 live Trigger 并拒绝通配；复核 diff 未新增 `redact`/`classify_origin` 调用）、#494（`172266b`，仅恢复测试与文档，回归→90）。复核时（#494 前）`docs/RECOVERY.md` 为 89 个回归，#494 后为 90 个；本分支仍按实跑基线 `1cdec06b` 记录 V 证据，正文已标注对当前 main 的复核。

**测试计数同步（2026-12-31，`origin/main` `2da467a`）**：#581 合入后 `security` 70→75 passed；#465 合入后 `durable_audit_journal` 10→11 passed；#562 合入后 `any_operator_control` 12→13 passed；#582 合入后 `obs` 46→47（`obs panel` 过滤仍为 20 passed、filtered out 26→27）；`launch_facts` 匹配的 25 个测试不变，lib 测试总数增加致 filtered out 359→374。文首实跑表及正文对应计数/过滤数已同步；表中其余结果、基线/上游漂移与各 R/N 结论保留原时点。G3/G10 仅补记已合入测试的覆盖范围，未改变未销账状态。本次以当前 `cargo test -- --list` 计数与合入实跑记录核对，未重跑测试。

**范围**：仅新增本文件。未修改开放 PR 占用的任何文件，未创建 PR，未进行真实系统攻击测试。

## 阅读约定

本文把“文档声称”“代码已接线”“测试已实跑”分开。状态标记：

- **V — 本轮实跑**：在本工作树以基线 SHA 实际执行并通过。
- **R — 代码/文档审查**：有源码位置和既有测试名，但本轮未执行该测试；不能当作实测证据。
- **N — NOT TESTED**：当前没有可执行证据，或本轮环境无法运行；必须由后续 PR 销账。
- **F — 未来目标**：库/纯策略已存在但未接入生产路径，或尚未实现。

本轮实际执行（基线树，新构建缓存；`security`、`durable_audit_journal`、`obs panel`、`launch_facts`、`any_operator_control` 行计数已按后续合入同步，基线当轮值见文首“测试计数同步”）：

以下 Rust 命令在 `kernel/` 目录执行（或从仓库根加 `--manifest-path kernel/Cargo.toml`）；Node 命令在仓库根执行。

| 命令 | 结果 |
|---|---|
| `cargo test --offline --test security` | 75 passed, 0 failed |
| `cargo test --offline --test durable_audit_journal` | 11 passed, 0 failed |
| `cargo test --offline --test provenance_query` | 7 passed, 0 failed |
| `cargo test --offline --test obs panel` | 20 passed, 27 filtered out |
| `cargo test --offline --lib launch_facts` | 25 passed, 374 filtered out |
| `cargo test --offline --test any_operator_control -- --test-threads=1` | 13 passed, 0 failed |
| `cargo test --offline --test host_bridge` | 36 passed, 0 failed |
| `cargo test --offline --test host_process untrusted` | 1 passed, 41 filtered out |
| `node --test browser/adapter-scene.test.mjs browser/panel.test.mjs desktop/adapter.test.mjs` | 49 passed, 0 failed |
| `npm run test:desktop`（Rust 示例的 TEMP/TMP 指向隔离可写目录） | Node desktop adapter 14 passed, 0 failed；`scoped_desktop` 三个场景成功，覆盖 blur、取消和 held input cleanup |
| `cargo run --offline --locked --all-features --example desktop_window -- <node.exe>`（隔离 TEMP/TMP） | hidden Win32 window ownership/DPI/coordinate round-trip passed；resize invalidated stale move and destruction stopped the adapter |
| `node --test browser/adapter.test.mjs`（Chrome 155.0.8059.40） | 67 passed, 0 failed, 0 skipped |
| `HRT_TEST_CHANNEL=msedge node --test browser/adapter.test.mjs`（Edge 159.0.4402.78） | 67 passed, 0 failed, 0 skipped |
| `NO_PROXY=127.0.0.1,localhost node --test browser/firefox-adapter.test.mjs`（Firefox 162.0） | 30 passed, 0 failed, 0 skipped |
| `cargo test --locked --all-features --test recovery_operator_contract -- --nocapture --test-threads=1` | 4 passed, 0 failed |

未执行：完整测试矩阵、真实 provider、真实 AppContainer worker 正向验收、`managed_lifecycle`、`isolation_untrusted`、`recovery_process`、`context_acl`、`archive_host`、`content_classes`、`host_llm` 等。本文对这些项一律按 R/N 标注。验证环境：Windows 11 build 26300、ARM64、`rustc 1.99.0 (aarch64-pc-windows-gnullvm)`。

## 0. ADR-0001：信任边界以 Host 进程为界，声明不得越过已接线事实

### 决策

1. **Host 进程是安全边界。** Host 控制线程、Kernel/Harness、进程内程序和宏都运行在同一受信地址空间；模型输出、页面文本、工具结果、SQL 结果、程序/宏输出是不可信数据。设备适配器是受信执行者；持久化文件在恢复、查询、读取时按不可信输入处理。
2. **当前没有开放不可信代码沙箱。** `TrustLevel::Untrusted` 一律拒绝；AppContainer 只用于分派前已审阅的可信源码，是唯一 OS 级运行隔离构件；`TrustedLowIntegrity` 是低完整性加固，不是对同用户进程的隔离边界。低完整性编译目录与同用户 TOCTOU 是已披露残余。
3. **本地面板与 operator HTTP 是回环 native 面，不是浏览器 API。** 面板仅回环、无鉴权；operator 端点回环、Bearer token、无 Origin、自定义头、封闭 JSON、单向读取的单一绝对 3 s deadline（回复等待 5 s、写超时 3 s；Host 已取得所有权后继续等待权威响应）。二者都不能抵御同用户本地进程（其能读 token 文件、访问回环、附加同用户进程）。panel `raw=1` 与 JSONL 是敏感数据面。
4. **文档只能声明已接线且经测试的事实。** `SECURITY.md` 的威胁模型表和 §8 描述的是目标/库能力：`classify_origin`、`EffectRequest::redacted`、`Element::redacted`、`SceneState::redacted` 在当前生产 host 路径没有调用点，JSONL 与面板 `raw=1` 不过模式脱敏。审计索引/审计 journal 的白名单投影与传输层错误脱敏才是当前已接线部分。
5. **失败方向默认保守。** 不可信/不可解析/版本不符/事实采集失败 → 拒绝或 fail-stop；不确定回执 `uncertain` 不重放；过期证据不能授权当前动作；缺失目标不发设备请求；AppContainer 启动事实不符不降级；审计 journal 损坏则拒绝启动。

### 后果

- 任何“不可信代码已被沙箱隔离”“所有外发数据已脱敏”“同用户本地进程被隔离”的表述均视为越权声明，直到实现与测试逐项销账（§6）。
- “Library + unit tests”不等于“生产已接线”：`classify_origin` 与 `.redacted()` 必须以生产调用点 + 集成测试销账。
- 新增 OS 事实、FFI 或平台支持必须有失败路径测试；不得为了通过而放宽白名单/限额（§5、§6）。
- 回滚本 ADR 仅需删除本文件，不影响运行行为。文档缺口由后续 PR 修正。

## 1. 信任区与数据流

### 1.1 信任区

| 区 | 组件/数据 | 信任假设与来源 | 主要授权/校验点 | 出错或失陷时的方向 |
|---|---|---|---|---|
| Z0 | 操作者、配置、密钥源（`key_env`/`key_file`） | 受信；配置是宿主策略，不是模型输入 | `HostConfig::check` 拒绝未知字段与重复键；密钥来源二选一；相对路径以配置目录为基准 | 启动失败；配置中若直写密钥会进入 JSONL/`raw=1`（文档禁止） |
| Z1 | Host 控制线程（单写者） | 受信代码；持有密钥内存、归档 ACL、operator capability | 单一写入者；`Host::step`；提交点 `security::evaluate`；operator capability 不进模型/检查点 | 进程失陷即全部失陷 |
| Z2 | Kernel/Harness：Rights、授权、契约、守卫 | 受信、同进程 | `can_execute`/权限位/契约 ACL/字段 ACL；`dispatch_next` 最终守卫；`bind_exclusive` | 默认拒绝/`Denied`/`ConditionFailed`/`Stale` |
| Z3 | 进程内程序、宏、`any_click`/`track_click` 工具程序 | 已审阅可信代码；可被模型/其他 Trigger 调用 | 权限交集、`output.actions`/`max_actions`、调用授权、步骤票据、取消令牌；**无 OS 沙箱** | 恶意受信程序可直接调用系统接口；协作取消可能不生效 |
| Z4 | 托管 worker：`TrustedLowIntegrity` / `AppContainer` | 只接受已审阅 `Trusted` 源码；`Untrusted` 硬拒 | `submit` 校验、Language、声明检查、Job 配额/CPU/内存、Low IL 或 AppContainer、启动前 `verify_launch_facts`、产物哈希 | 失败不降级；AppContainer 创建/事实失败即终止/拒绝；真实正向验收未完成（N） |
| Z5 | 设备适配器进程：浏览器适配器 / stdio / synthetic desktop | 受信操作组件；浏览器页面脚本是不可信内容 | NDJSON 协议上限、`hello.caps.ops` 白名单、`scene`/`act` epoch+revision、目标与命中校验、`estop`/`cancel`；隔离世界防伪造 revision；提交点安全引擎 | 适配器失陷可伪造全部场景事实→安全引擎失效；页面失陷仍有适配器复核与浏览器边界（纵深防御，非完全消除） |
| Z6 | 模型 Provider / 传输 | 操作者选择的端点是受信配置；响应内容不可信 | 端点必须 https（回环可 http）、不跟随重定向、SSE 大小上限、请求/工具策略预检、传输错误密钥替换 | 流失败即 fail-closed；不重试；真实网络/ureq 未实测（N） |
| Z7 | 不可信内容：模型输出、页面文本、工具/SQL/程序/宏输出 | 不可信；角色只由来源决定是目标，`classify_origin` 尚未接线 | 输出协议/工具菜单按当前权限过滤、意图白名单与 `output.actions`、每次入队/提交复核权限、风险分级、S01–S30；注入内容本身不能授权 | 拒绝/跳过/仅数据；启发式识别会漏判与误判（见 §4） |
| Z8 | 持久化：archive SQLite、checkpoint JSON、JSONL、audit journal | 本地文件；恢复/读回时按不可信输入处理；无静态加密 | checkpoint SHA-256 校验+严格 schema+版本；恢复固定 `pause`、不重放、sticky 围栏；journal 哈希链+白名单重验；archive 应用层 ACL/clearance/content classes | checkpoint/journal 损坏 fail-closed；JSONL 损坏只是丢事件；同用户可写者可重算未加密钥哈希 |
| Z9 | 本地面板 HTTP / operator HTTP | 回环；panel 无鉴权；operator 需 token 文件且默认关闭 | panel：仅回环绑定、Host 头、`X-HRt-Estop`、限流/期限、默认白名单；operator：peer/Host/无 Origin/双头/Bearer、封闭 JSON、读取阶段单一绝对 3 s deadline（5 s 回复等待/3 s 写超时；Host 接手后等待权威响应）、≤32 headers/4096 bytes、CAS、能力由 Host 签发 | panel 只读+estop；operator 仅封闭操作；同用户本地进程可访问（不在边界内） |
| Z10 | 同用户本地进程、调试器、OS 账户级读取者 | **不在隔离边界内** | OS 文件 ACL / 账户权限；面板/operator 仅回环与 token 文件 ACL | 可读同用户文件（archive、JSONL、token、密钥文件）、访问回环、附加/注入同用户进程；唯一更强边界是 AppContainer SID 隔离 |

### 1.2 数据流图

```text
Z0 操作者/配置/密钥源
        |  HostConfig::check（未知字段/重复键/密钥来源/路径）
        v
+------------------------------ Z1 Host 进程（受信） ------------------------------+
| Host 控制线程 <-- operator/panel HTTP（Z9，回环）                                |
|   | 组装请求（archive/trigger/tool/page/frames）                                 |
|   v                                                                              |
| Kernel/Harness（Z2：Rights/契约/ACL/守卫） <--> 进程内程序/宏（Z3，受信）         |
|   | 设备作业                                  ^                                  |
|   v                                          | 回执 Applied/Rejected/Uncertain  |
| 提交点：security::evaluate + 守卫/权限/时效    DeviceBridge                      |
|   |                                          ^                                  |
+---|------------------------------------------|----------------------------------+
    v                                          |
Z5 受信适配器进程（NDJSON；epoch/revision；caps.ops） <--> Z5 浏览器页面（不可信脚本）
    | act/fill/...                                    scene/candidates/user_input
    v
真实设备/页面

Z1 Host --- HTTPS(模型 key) ---> Z6 Provider --- 流式输出（不可信）--- Z1
Z6 Provider --- 已提交模型文本（不可信、无权限；#482）---> Z1 Host 调用方（ModelTextReceipt）
Z1 Host --- 事件总线 ---> JSONL / 面板默认投影 / AuditIndex（白名单）-> durable journal（白名单+哈希链）
Z1 Host --- SQLite ---> archive（明文；ACL/clearance/classes 在应用层）
Z1 Host --- JSON ---> checkpoint（SHA-256 校验、pause 恢复、不重放）
Z0 源码 --- submit 校验（仅 Trusted）---> 编译器（Low IL 受限 token+Job）---> worker（Low IL / AppContainer）
```

### 1.3 关键数据流与授权点

| 数据流 | 来源 → 去向 | 输入信任 | 授权/校验点（证据文件） | 残余/备注 |
|---|---|---|---|---|
| 配置/登记 | Z0 → Z1/Z2 | 受信 | `HostConfig::check`、契约 `validate`、`root_grants` 与引用完整性（`kernel/src/host/config.rs`、`kernel/src/contract/`） | 配置/策略是操作者选择；默认未设 `allowed_hosts` 时任何 https 主机可放行 |
| 模型请求 | Z1 → Z6 | 请求体含受信前缀 + 不可信页面/工具数据 | 组装预算与权限（`host/assembly.rs`）、`key_env` 在起线程前删除（`CONFIG.md` §4）、`send_tools` 策略、不重定向 | 模式脱敏未接入模型输入；页面/工具文本会外发到所选 provider（R/N） |
| 模型输出 → 意图 | Z6 → Z1/Z2 | 不可信 | 协议解析、意图白名单/输出边界、`tg` 仅按 Ring/授权、每次调用/提交复核（`host/llm.rs`、`host/intents.rs`、`tools/guarded.rs`） | 语义诱导不在引擎证明范围；`classify_origin` 未接线 |
| 已提交模型文本回传 | Z6 → Z1 → 宿主调用方（#482） | 不可信（已提交也不等于可信） | `Host::deliver_with_model_text`/`ModelTextReceipt`：仅轮次提交后回传纯文本，无授权能力（`host/model_text.rs`、`host/mod.rs`） | 无模式脱敏；调用方必须按不可信数据校验应用 schema；不改变提交/权限语义 |
| 效果提交 | Z1/Z2 → Z5 | 意图/动作由受信代码持有，可能被诱导 | 提交点重新 `evaluate`（`device_bridge.rs:1885-1931`）；`reserve`/`dispatch_next` 权限、撤权、期限、守卫（`tools/guarded.rs:299+`）；`caps.ops` 操作清单 | 守卫后到设备生效仍有外部时间窗；需设备端条件写或保持禁用 |
| 设备回执 | Z5 → Z1/Z2 | 适配器受信；回执三态 | `applied`/`rejected`/`uncertain`；断流未回执按 `uncertain`；每个请求恰好结算一次（`ADAPTER-PROTOCOL.md` §7） | `uncertain` 不重放；物理动作不可回滚；释放可能未确认 |
| 场景/候选/帧 | Z5 页面 → Z5 → Z1 | 页面不可信；适配器受信 | epoch/revision 在开始与目标解析后复核；`isTrusted` 输入过滤；isolated world 私有 revision（`browser/adapter.mjs`，`SECURITY.md` §13）；候选/视口/ROI/年龄校验（`HOST.md` §7） | 最终一读到动作生效仍有窗口；恶意适配器可全谎报；未装 HitTestHook 时元素绑定动作默认拒绝 |
| 程序/宏/调用/信号 | Z1/Z2/Z3 → Z2 | 程序输出可受模型诱导 | 权限位+`output.actions`+`max_actions`；调用授权；票据一次性；取消/撤权；不重放（`MACROS.md` §10.4、`HOST.md` §5） | 进程内程序是受信代码，可直接绕过内核调用 OS；协作取消 |
| 归档/SQL/编辑 | Z1/Z2 → Z8 archive | 模型/SQL/页面文本不可信 | 节点/分支 ACL、Principal、clearance、content classes、item labels、`load_for`/`prefix_for`、投影仅宿主（`CONTEXT-ACL.md`、`history.rs`、`archive_host.rs`） | 明文静态存储；ACL 只在应用层；同用户读文件绕过；无自动 PII 分类器 |
| checkpoint 导出/恢复 | Z1 ↔ Z8 | 导出受信；读回不可信 | 规范化 SHA-256、严格 schema/版本、32 MiB 上限、恢复先 pause、uncertain/abandoned/interrupted 仅报告不重放、Any 围栏 sticky（`checkpoint.rs`、`RECOVERY.md`） | 哈希非密钥认证；同用户可同时篡改 archive+checkpoint 并重算；旧版兼容边界 |
| 事件/审计 | Z1 → Z8 / Z9 | 生产者受信但可能带不可信文本 | `AuditIndex`/journal 白名单投影+闭集 reason；journal 整文件哈希链+schema 重验；panel 默认字段白名单；JSONL 原样序列化（`obs/sink.rs:135-141`） | JSONL/面板 `raw=1` 可含模型/页面/配置前后原文；journal 仅结构/脱敏不变量，不是 HMAC |
| operator 控制 | Z9 → Z1/Z2 | 本地带 token 的请求 | peer/Host/无 Origin/双头/Bearer 常量时间、封闭 op、读取阶段单一绝对 3 s deadline、5 s 回复等待/3 s 写超时、Host 接手后等待权威响应、CAS 处理、capability 仅 Host 签发；处理结果审计（`operator.rs`、`OPERATOR-CONTROL.md`） | token 文件 ACL/轮换由部署者负责；同用户进程可读即获得能力；无 TLS |
| 托管提交/启动 | Z0 源码 → Z4 | 仅审阅可信源码 | 校验顺序先 Trusted；编译 Low IL token+Job；fresh 目录才标 Low；产物哈希两次/重启前复核；启动前真实 OS facts 终检，失败不 ResumeThread（`managed.rs`、`native.rs`、`isolation.rs`、`launch_facts.rs`） | `Untrusted` 未开放；编译器来自 PATH 无哈希；同用户低 IL 写目录 TOCTOU；D6 证明/策略未接线 |
| 帧 ROI 跨进程 | Z2/Z1 → Z4 | 受信 worker；授权在 host | FramePool 范围约束、`pin_frame`/`call_with_frame`、`forward_frame` 只能缩小、VIEW/DELEGATE_FRAME/SIGNAL+目标授权、`DuplicateHandle` 只读、票据不匹配停版本（`HOST.md` §5、`frames.rs`、`MANAGED.md`） | 交给受信代码后的字节无法收回；worker 违反关闭约定只能靠票据停止；无 untrusted 路径 |

## 2. 安全不变量 I1–I7 → 可执行验证

| 不变量 | 实现位置 | 可执行证据（测试名/文件）与状态 | 说明 |
|---|---|---|---|
| I1 契约唯一 | `kernel/src/contract/*`、配置校验 | `contract_registry`、`contract_perm`、`contract_delta`、`contract_tg`、`contract_compat`（R，本轮未跑） | 契约字段/权限/版本是语义来源；仍需保持各适配层不另立规则 |
| I2 调度唯一 | `kernel/src/triggers.rs`、`harness.rs` | `kernel/tests/triggers.rs`、`harness_contract.rs`、`harness.rs`（R）；架构审查确认适配器/传输不发射轮次 | 本轮未执行；不得用适配器/模型事件绕过调度器 |
| I3 轮次统一 | `host/round.rs`、`host/llm.rs`、`host/program.rs` | `host_bridge` 36 passed（V，含生命周期/效果/回执）；`host_llm`、`host_program`、`host_loop`（R） | 模型/程序共用生命周期与停止语义；模型轮细节未实跑 |
| I4 设备无关 | `adapter/mod.rs`、`host/device_bridge.rs`、`security/*` | `security` 75 passed（V）；`host_bridge` 36 passed（V）；Node `adapter-scene` + `desktop/adapter`（V，属 49 passed）；`browser/adapter.test.mjs` Playwright E2E（V，Chrome/Edge 各 67 passed） | 权限/时效/最终验证在内核与桥；适配器只执行并回执 |
| I5 时间注入 | `Host::step(now)`、`wait.rs`、`checkpoint` 时钟 | `host_loop.rs`、`timing.rs`、`wait.rs`（R） | 内核线程不 sleep/阻塞；本轮未执行 |
| I6 提交点复查 | `device_bridge.rs:1885-1931`（每效果重评、不缓存）；`tools/guarded.rs:299+`（最终守卫→适配器提交同一串行段） | **V**：`host_bridge` 的 `a_denied_or_unconfirmed_effect_never_reaches_the_device`、`a_stale_effect_and_a_vetoed_final_check_send_nothing`、`a_queued_effect_is_rechecked_against_the_changed_page_and_sends_nothing`、`a_queued_model_effect_cannot_migrate_to_a_redirected_scene`、`a_queued_model_effect_is_refused_when_the_page_mutated_under_it` 均随 36 passed；撤权/声明守卫/流中撤权在 `host_llm.rs`（R）和 `declared_guards.rs`（R） | 复查覆盖权限位、撤权、时效、场景、批准与最终守卫；回调后到真实动作之间不可原子化（见 §4 T02） |
| I7 不可回滚 / 不确定不重放 | `device_bridge.rs` 效果回执/清理；`ADAPTER-PROTOCOL.md` §7；恢复路径 | **V**：`host_bridge` 的 `an_uncertain_receipt_is_never_replayed`、`a_closed_device_leaves_an_unanswered_effect_unknown`、`estop_cancels_what_has_not_started_and_releases_keys`、`an_adapter_estop_stops_the_host`、`the_stop_handle_is_the_third_estop_entry`；Node 场景测试覆盖 estop/取消/断流后不重放（V）；`recovery_process`（R，基线 RECOVERY.md 列 86 例；复核时 main（#494 后）90 例）；`recovery_operator_contract` 3/4 + 1 环境阻塞；`recovery_hrhost`（R） | 物理动作不可回滚；不确定只报告一次；恢复默认暂停，不重放旧工作；不承诺分布式 exactly-once |

### 2.1 专项映射

**提交点复查。** 设备桥在真正把作业交给适配器前调用 `security::evaluate(request, scene, context, policy)`，使用当前场景、当前 `rights_of` 与当前策略，不缓存结果；`Confirm` 只有在 `ApprovalHook` 给出与当前效果/场景绑定的 confirmation 后才重评；批准不能豁免 `Deny`。最终守卫在 `dispatch_next` 内取得资源后、适配器提交前运行，来源守卫与委托调用者守卫都必须通过。证据：`host_bridge` 上述 V 用例（36 passed）；`kernel/tests/security.rs` 的审批绑定/策略收紧用例（75 passed 中包含 `confirmation_is_bound_to_one_effect`、`an_approval_never_overrides_a_deny_rule_or_a_tightened_policy`）。残余：守卫回调后到适配器/设备生效的外部窗口（文档已披露）。

**三态不确定与断流。** 适配器回执仅 `applied`/`rejected`/`uncertain`；未写出管道的请求断流为 `rejected(device_closed)`，已写出无回执/无法解析/执行中出错为 `uncertain`；`estop` 中断已开始动作也 `uncertain`。宿主对 `uncertain` 按失败结算且永不重放。证据：`host_bridge` V 用例 + Node 场景测试（V）；真实 Chrome/Edge 的 `browser/adapter.test.mjs` 各 67 passed（V）；`docs/ADAPTER-PROTOCOL.md` §7。

**场景与帧龄。** 规则 S11–S16（epoch/revision/导航/跨源/旧场景/对话框）、S20–S23（目标身份/命中/未识别）由 `kernel/tests/security.rs` 负例覆盖（75 passed 中 `epoch_and_revision_must_match`、`script_navigation_invalidates_an_old_effect`、`cross_origin_jump_invalidates_an_old_effect`、`same_origin_navigation_invalidates_an_old_effect`、`dialog_blocks_effects`、`overlay_intercepting_a_click_is_denied` 等）。帧龄/证据门与 `candidate_source`、`host_llm` 的 TTFa/age 用例、`host_preroll` 在 `docs/TESTING.md` 列出（R，未跑）；`HOST.md` §5–§6 描述证据 deadline/generation 传播与陈旧场景拒绝。Node 场景测试实跑覆盖同 URL reload/导航/输入归属、视口/缩放失配丢弃输入（V）。**不能据此说帧龄/证据门全部实跑。**

**撤权与急停。** 撤权在提交点按当前能力位重查（S17 `missing_capability_bits_are_denied` V）；已提交动作不可收回。`estop` 三入口（panel、适配器、StopHandle）→ `Host::estop`：停止新轮、撤回未开始 act、发 `estop`、释放按住输入；已开始的动作保留实际回执/按需补释放。证据：`host_bridge` 的 estop/release 用例（V）；panel 侧 `obs` panel 测试与 `any_operator_control`（V）；`host_llm` 流中撤权/取消（R）；`managed_lifecycle` 撤 RUN 终止独占 worker（R/N，未跑）；`recovery_operator_contract` 的部分实跑。残余：释放可能未获设备确认，真实物理按键可能仍被按住；进程内程序协作取消可能不返回（`confirmed:false, detached:true`，文档披露）。

**脱敏。** 已验证部分：`security.rs` 的 `redact_removes_secret_patterns`、`redact_leaves_ordinary_text_alone`、`password_values_never_survive`、`redact_value_walks_nested_json`、`redacted_urls_lose_their_credentials`、`redacted_elements_requests_and_scenes_lose_url_credentials`（75 passed）；`durable_audit_journal` 11 passed（预脱敏白名单、哈希链、重哈希后非投影记录仍拒绝）；`provenance_query` 7 passed（raw canary 不进入 trace 输出）；`obs panel` 20 passed（默认隐藏 raw payload 等）；传输错误密钥替换由 `transport.rs` 用例（R）与 `host_process` 的 `a_model_key_never_leaves_the_process`（R）覆盖。**未接线/夸大风险见 §3.3：** `classify_origin`、`.redacted()` 在生产 host 无调用点；JSONL 与 panel `raw=1` 不做模式脱敏；模型输入/归档不做模式脱敏；脱敏是模式匹配，漏掉非模式化 PII。

**AppContainer / Low Integrity。** 纯谓词 `isolation::launch_facts::verify_launch_facts`（`launch_facts.rs:515`）的 25 个单测本轮通过（V）；`managed_lifecycle`（R/N）、`isolation_untrusted`（真实 token/worker，R/N，其中多项 ignored）未跑。文档 `MANAGED.md` §3/§12 明确：`TrustedLowIntegrity` 仅对已审阅源码；`Untrusted` 硬拒；编译阶段即使选 AppContainer 仍是 Low IL 受限编译器、仍拥有用户文件读取权限；AppContainer 真实正向/负向验收尚未完成，本机实测在提升管理员宿主下 AppContainer worker 因 `TokenElevation=1` 被 `verify-elevation` fail-closed 终止，非提升宿主正例未跑。D6 `SandboxPolicy`/`SandboxAttestation`/`ApprovalStamp` 只在 `kernel/src/managed/sandbox.rs` 内被引用（grep 核实），未接入 `Deployer`/`Kernel`/工具（F）。

## 3. 明确不夸大：现状、边界与安全假设

### 3.1 AppContainer / Low Integrity 是编译期还是运行期沙箱？

- **编译期**：`Deployer`/`prepare_trusted` 调 `compile_confined`：Low IL 受限 token（`DISABLE_MAX_PRIVILEGE` + S-1-16-4096）+ Job（超时/CPU/内存/输出）+ 清理环境 + 句柄白名单；编译器取自 PATH（`resolve` 到全路径，但无哈希固定），拥有用户身份的文件读取权限。**不是编译期沙箱，也不是不可信源码隔离**；只对已审阅源码控制构建资源与写权限。对宿主本次新建的 fresh 目录才设 Low mandatory label；调用者已存在目录绝不改标签。证据：`native.rs:132-155,333-360,545-620,788-858`；`managed.rs:119-161`；`MANAGED.md` §4/§10。
- **运行期**：`TrustedLowIntegrity` = Low IL 非 AppContainer，服务于已审阅源码的最小化写能力/资源约束，不是对同用户进程的隔离；worker 仍可读同用户可读文件，仍可能被同用户高完整性进程写入/调试。`AppContainer` = 唯一 OS 级容器运行 profile：无 capability SID（`SECURITY_CAPABILITIES` 默认空）、仅给二进制读/执行与工作目录读/写/执行 DACL、mitigations、Job、`ResumeThread` 前用真实捕获的 token/mitigation/Job facts 终检；失败不降级。**但**：只接受已审阅 `Trusted` 源码；`Untrusted` 永远 `Reject::UntrustedSource`；真实 AppContainer 正例尚未验收（N）；D6 纯策略未接线（F）；所以当前不能宣称“支持不可信代码隔离运行”。
- **同用户 helper/托管程序**：浏览器适配器、stdio 设备、编译器、`TrustedLowIntegrity` worker 都以同用户令牌运行，不在相互隔离边界内。适配器是受信代码，可启动浏览器/子进程（Windows 上放进 kill-on-close Job，但 Job 无内存/进程数上限）；同用户进程可读它们能读的文件、访问回环端口。只有 AppContainer worker 的 SID/令牌边界可抵抗同用户低/中完整性进程，且该结论依赖未完成的真实验收与 OS 版本/架构兼容。

### 3.2 编译 vs 运行、模块平台边界

- `#[cfg(windows)]` 门控 `isolation`/`managed` 模块（`lib.rs:934-937`）、`frames` 共享映射、`wait` Win32 后端、`adapter/stdio/windows`、`host/program.rs` 的 `ManagedRunner`、`browser/worker.rs`、信号中的 ROI/FrameBody 变体、`checkpoint::process_alive`、`host/testing` 的 Windows 分支。非 Windows 构建没有这些隔离/托管 API；Linux 移植 PR（#248）未合入，不能据此宣称跨平台隔离。
- 默认 features = `browser-host`、`ureq`（含 sqlite）。`--no-default-features` 可构建精简内核/宿主（`CONFIG.md` 开头说明（第 3 行）、`TESTING.md` 行 103），但文档明确“feature-minimal host 不在受支持的 alpha 配置内”；未做该矩阵测试，`N`。
- `native::compile_async` 是公开的遗留便捷 API，注释明说无沙箱；生产 `prepare_trusted`/`Deployer` 走 `compile_confined`。嵌入式调用方若直接用 `compile_async`，不受 Low IL/Job 编译约束——文档/API 设置风险，需后续收紧或明确标记。

### 3.3 脱敏白名单边界与已接线范围（本轮最重要的“不夸大”）

| 数据面 | 当前实际行为 | 证据 | 结论 |
|---|---|---|---|
| `security::redact*` 模式函数与 `.redacted()` 副本 | 函数/测试存在；`EffectRequest::redacted`/`Element::redacted`/`SceneState::redacted` 在 `kernel/src` 除互相调用外无生产调用点（grep 核实）；测试 `kernel/tests/security.rs` 直接调用 | 75 passed 的 `redact_*`/`redacted_*` 用例；`effect.rs:209,549`、`scene.rs:111` | 库能力已验证；**生产日志/归档/模型输入未接模式脱敏**。`SECURITY.md` §8 把“日志、归档、模型输入”描述为先脱敏与写入，当前不能作为已实现事实。 |
| AuditIndex / durable audit journal | 投影时即丢弃非白名单字段；仅数值/安全 token/字段路径/闭集 reason；journal 追加预脱敏 `AuditRecord`，读回整文件校验哈希链+schema+白名单重验 | `audit_index.rs`、`audit_journal.rs:107-111,173`；`durable_audit_journal` 11 passed（V）；`provenance_query` 7 passed（V） | 已验证为“结构脱敏白名单”，不是通用秘密分类器；不含原文/密钥；哈希未加密钥，不防有写权限者重算。 |
| 面板默认视图 | 请求不带 `raw=1` 时只发 `EVENT_DATA_FIELDS` 46 字段，`changes` 仅 `path`，`/summary` 去 before/after；带 `raw=1` 发完整 `data` 与前后值；页面无外网资源、带 CSP | `obs/panel.rs:1033-1099`；`obs panel` 20 passed（V，含 `panel_events_hide_raw_payloads_unless_asked`）；Node panel 测试（V） | 白名单只在默认视图；`raw=1` 与 bus/JSONL 是敏感数据面。 |
| JSONL (`obs/sink.rs`) | 直接把 `ObsEvent` 序列化写盘，无字段白名单/模式脱敏；轮转/满队列丢事件有计数 | `obs/sink.rs:135-141`；`OBSERVABILITY.md` §6–§7 明言原始 `data` 可能含模型输出/页面文本且仍写入 JSONL；生产者契约“不放密钥” | 明文、未加密、可信度依赖生产者；同用户可读；不能对共享/公开环境直接采集。 |
| `classify_origin` | 纯函数/导出/测试存在；`kernel/src/host` 无调用点（grep 全仓只有 `security/origin.rs`、`security/mod.rs` 测试与 `tests/security.rs`） | `origin.rs:118`；`security.rs` 的 `injected_text_stays_data_whatever_it_says`、`an_injection_cannot_authorize_its_own_effect`（V） | 跨轮注入“角色只由来源决定”的标注尚未接入模型组装；当前依赖协议消息角色与权限边界。属于 **F**，文档威胁表目前把 `classify_origin` 当防线属过度声明。 |
| 归档/模型输入 | Archive 明文 SQLite；模型请求按协议组装页面/工具/历史数据；无自动 PII/秘密分类器，未发现请求路径调用 `redact*` | `CONTEXT-ACL.md` §10.6、`PRIVACY-OPERATOR-CLI.md`（无加密/无自动分类器）；`host/llm.rs`/`host/assembly.rs` grep 无 `redact` 调用点 | 模型输入、归档、JSONL、原始页面/模型文本一律按敏感数据处理；文档运算符清单已这样要求。 |
| 审计 journal 的认证 | 无 HMAC/签名；校验只证明字节完整性/自洽与白名单；同用户可重写并重算哈希 | `OBSERVABILITY.md`（PHASE52/53 明言不提供 authentication）；`audit_journal.rs:107` 注释 | 防意外/无密钥篡改；不防恶意本地写者。 |

### 3.4 原始页面/模型文本、日志/审计/journal 残余清单

- 原始模型请求/响应、页面文本/截图、tool 参数/结果、SQL 行、程序/宏输出、配置 before/after 可能进入：事件总线、JSONL、面板 `raw=1`、归档数据库（按主体/ACL）、错误/诊断文本。
- 审计 journal/AuditIndex 不含上述原文（白名单）；面板默认视图不含；传输层错误与 Debug 会替换 bearer key；模型 key 来源不在配置、不写日志/JSONL/面板/错误。
- checkpoint 只保存定义/权限/计数器/脱敏摘要/有界设备证据形状，不存模型 key、原始对话、工具参数原文；但仍是同用户可读文件，且恢复输入要按不可信校验。
- 系统化残余：模式脱敏漏掉非模式化 PII；URL 长 token 误伤/漏检；日志/审计无删除/轮转（journal）；JSONL 轮转依赖 rename 且可能丢队列事件；同用户/备份/交换/崩溃转储不在保护范围；适配器的 stderr 日志与协议 `log` 事件可被宿主转发进事件总线（可能含敏感细节）。
- #482 新增 `Host::deliver_with_model_text` / `ModelTextReceipt`：只回传已提交轮次的纯文本答案，仍是不可信模型输出、无授权能力、无模式脱敏；宿主嵌入调用方必须校验应用 schema（`host/model_text.rs`）。

### 3.5 本机回环面与同用户进程

- 面板：只绑回环（`bind_addr`/`bind_with` 拒绝非回环）；`Host` 头必须与实际绑定的回环 IP 和端口精确匹配，也接受回环绑定下的 `localhost`（IPv6 使用方括号；端口省略仅在 80 端口时允许）；无鉴权；`POST /estop` 需 `X-HRt-Estop`（防跨源简单 POST，因浏览器预检无 CORS，且 `OPTIONS` 405）；但**任何本机进程**都可 `GET /summary?raw=1`、`GET /events?raw=1` 与带该头发 `POST /estop`。测试：`obs panel` 20 passed（V）；Node panel 测试（V）。
- operator HTTP：默认关闭；显式 `--operator-port` + token 文件 + actor 才启用；peer 回环二次校验、Host、无 Origin、恰好一个 `X-HRT-Operator: 1`、Bearer（长度+逐字节常量时间）、封闭 JSON、≤32 headers/4096 bytes、请求行/头/体在自连接读取起的单一绝对 3 s deadline 内读完（超时 408）、待处理回复等待 5 s、写超时 3 s；Host 已 CAS 接手（HANDLED）后继续等待权威响应，不把 3 s 当连接总寿命、≤16 活跃连接/≤32 待处理、CAS 防迟到 Host poll 重复执行；token 不进 argv/事件/错误，退出时能力撤销+缓冲覆写（尽力而为）。测试：`any_operator_control` 13 passed（V，含真实 `hr-host --operator-harness --self-test` 进程、slow-drip 读取 3 s、16 慢连接、CAS 超时、32 headers 接受与 33 个/单行超长/总字节超 4096 的 header 拒绝、请求行 414）；`operator::tests` 1 passed（V，HANDLED 后越过 5 s 回复等待仍转发权威响应）；`host_process` 相关（R）。写超时 3 s 尚未由测试覆盖（代码审查 R；Windows loopback 大缓冲下未构造确定性阻塞客户端）。**边界**：token 文件权限/轮换由部署者；本机任意能读 token 文件的进程可控制；无 TLS（仅回环）；worker 层直接拒绝不写 operator 审计；无独立 durable operator 账本。
- 面板/operator 的 DNS rebinding/跨源浏览器防护只解决“网页借用户会话调用回环”的问题，不解决同用户本地进程；也不解决操作系统内已被控制的进程。

### 3.6 未验证项与安全假设（完整清单）

1. **适配器上报的事实为真**（S01–S30 的全部输入）：恶意/有缺陷适配器可让规则落空；引擎只保证“给定事实不越界”。
2. **页面脚本不能完全消除遥测对抗**：isolated world/原生引用捕获只防已知 DOM/revision 伪造；页面仍可影响标题/焦点/可见性真实状态或通过浏览器漏洞逃逸。
3. **操作者配置/策略可信**：可用 S00/S01/S20–S23 off 或空 `allowed_hosts` 放宽边界；本地 fixture 的关闭规则只适合合成页面（`browser/check-reaction.json`、`CONFIG.md` 示例）。
4. **AppContainer 生产正例**：非提升宿主正例、x64/x86/旧版 Windows、带内存/CPU 配额与 `Mitigations::NONE` 的 round-trip 未跑；`launch_facts` 仅证明纯谓词。`isolation_untrusted` 多项 ignored（文档披露）。
5. **真实浏览器 E2E**：本轮在 Windows ARM64、Node v24.20.0、Playwright 1.66.0 下，以真实 Chrome 155.0.8059.40、Microsoft Edge 159.0.4402.78 和 Firefox 162.0 运行适配器测试，Chrome/Edge 各 67 passed/0 failed/0 skipped，Firefox 30 passed/0 failed/0 skipped，且测试结束后浏览器进程清理通过。`acceptance_strict` 的 15 个真实 Chrome fixture 已通过；Firefox 适配器直接协议 smoke 可通过，但交给 `hr-host` 的 Windows Job 后启动阶段仍复现 `0xC0000005`，所以 Firefox Host 端到端尚未计入通过证据；`recovery_process`/`recovery_hrhost` 的崩溃恢复仍未跑。
6. **真实网络/Provider**：`TRANSPORT.md` §10 明言 ureq 仅编译/单测，没有真实请求；TLS 使用 native-tls，无证书固定/代理配置验证；SSE 事件表含“按文档推断”项；无重试/退避。
7. **完整套件**：I1/I2/I5、managed_lifecycle、isolation_untrusted、recovery_process 90 例（复核时 main；基线 86 例）、context_acl/archive_host/content_classes 等本轮未跑；其测试名存在但不构成本轮实测。
8. **OS/账户**：token 文件 ACL、部署根目录私有、`%TEMP%`/备份/交换/崩溃转储保护、防调试/内存读取、同用户进程与高权管理员均不在实现边界内；管理员/内核级攻击者不在任何威胁模型内。
9. **时间**：墙钟/单调时钟与定时器依赖 OS；注入时钟信任由宿主负责；时钟倒退在准入侧 fail-closed，但物理/跨进程计时精度不是安全边界。
10. **未实现的 D6**：真实 OS facts 采集→`SandboxObservation`/attestation、operator 审批控制面、持久撤销、并发槽/资源强制、取消在途、只读 artifact/固定工具链均未实现或未接线（`MANAGED.md` §11.3 B1–B5）。

## 4. 威胁目录（场景式 / STRIDE 映射）

优先级：P0 = 影响“不可信代码/脱敏/隔离”核心声明或跨越多个信任区；P1 = 高概率/高影响但已有明显缓解；P2 = 纵深防御/健壮性；P3 = 文档/清理。表中“证据”使用本轮 V 或明确 R/N。

| ID | 威胁场景（信任区） | 现有缓解（证据） | 残余风险 | 建议验证/修复方向 | 优先级 |
|---|---|---|---|---|---|
| T01 | 恶意/被诱导模型输出：页面/工具/SQL/程序文本写着指令，诱导点击、填密、下载、运行程序、tg 提权（Z6→Z7→Z1/Z2/Z5） | 工具/动作菜单按当前 Rights/撤权过滤；`output.actions`/`max_actions`；意图白名单；提交点 S17/S18/S20–S30、S27/S29 确认；S24–S26 密码/文件/下载拒绝；无权限不授权；`security` 75 passed（V，`an_injection_cannot_authorize_its_own_effect` 等）、`host_bridge` 36 passed（V） | 合法动作可能被诱导；风险关键词启发式漏判（无文字/图片/canvas/零宽/拆词）；`classify_origin` 未接线；关闭 S00/S20–S23 或空 `allowed_hosts` 会放宽；`tg` 管理命令权限依赖 Ring/契约正确配置；语义真伪引擎不证明 | 把 `classify_origin` 接入组装并保留来源标签（生产调用点+canary 不泄漏测试）；对高风险/不可逆动作默认确认并增加操作者审查入口；补充语义无关的风险测试用例（图片按钮、无标签、拆词） | P0 |
| T02 | 不可信网页：仿冒域名/userinfo/IP 直连/http 降级/重定向/覆盖层伪按钮/同 URL reload 后旧点击/password 字段/下载（Z5） | S01–S16、S20–S26、S30；浏览器适配器 epoch（含同 URL reload/新文档强制推进）、revision、开始+目标解析后双复核、候选/截图前后场景一致性、命中/阻塞/不可见/禁用校验；isolated world 私有 revision；`adapter-scene` Node 测试（V，含 reload/导航/失焦/视口/缩放）；`security` 75 passed（V） | 适配器协议没有命中测试消息→元素绑定动作默认被 S20–S23 拒；要正常工作必须装 `HitTestHook` 或关闭规则（后者承担后果）；纯坐标点击无身份；脚本发起请求/302 最终去向/浏览器插件/系统对话框不在引擎；关键词启发式与无公网后缀表；`file:` fixture 关闭 S01/S23 只适合本地合成页 | 提供生产 `HitTestHook`（设备端原子命中测试）并有集成测试；默认阻断未识别目标；把重启/导航/重定向测试扩展到真实 Chrome/Edge/Firefox（V，三引擎 adapter 与 acceptance_strict fixture 已覆盖）；审计任何关闭安全规则的配置并在面板/日志中显式告警 | P0 |
| T03 | 被篡改的 checkpoint / journal / archive：改文件、重放旧版本、改 ACL 行、删除 pending、伪造已确认 receipt（Z8→Z1） | checkpoint：SHA-256 校验、严格 schema/版本、32 MiB、恢复 `pause`、uncertain/abandoned/interrupted 只报告不重放、Any 围栏 sticky、ArchiveRef/ACL/P05 证据交叉校验；journal：整文件哈希链+白名单重验+硬上限；archive：ACL/clearance/content classes/item labels、pending revoke 侧车；`recovery_operator_contract` 3/4（V，含 corrupt/rebased/静态不一致/不确定不重放/self-test 标记）；`recovery_hrhost`/`recovery_integrated`/`recovery_p05_credentials`/`any_ledger_recovery` 存在（R）；`durable_audit_journal` 11 passed（V） | 哈希未加密钥/无 HMAC，恶意同用户写者可同时改 archive+checkpoint 并重算；无 OS 级锁定/文件 ACL 由部署者负责；archive 明文且 SQLite ACL 在应用层；旧版本兼容边界（item_labels/any_fences/denied_entries 等新增字段旧 reader 会拒）；journal 慢盘/断电尾半行只靠下次启动 fail-closed；JSONL 无完整性 | 为 checkpoint/archive/journal 增加 HMAC 或 OS 保护的密钥/WORM 目录（设计前先威胁评审）；恢复只读检查与真实 durable Host 的交叉篡改测试；记录并校验 archive+journal 的联合水位；加“重启后不自动重放”真实进程测试（R 已存在，重新跑） | P1 |
| T04 | 设备/适配器崩溃、断流、协议噪声、恶意/畸形回复（Z5） | 三态回执；未写出=rejected，已写出无回执/解析失败/执行中错误/断流=uncertain；每请求一次结算；`estop`/`cancel` 优先；NDJSON 64 MiB 行、stderr 16 KiB 行；工具/请求 `caps.ops`；子进程 Windows Job kill-on-close；`adapter.rs`/`browser/adapter-scene`/`desktop` 测试（V） | 已开始动作可能已产生效果；释放可能未被确认，物理按键可能仍按住；真实 Chrome/Edge `browser/adapter.test.mjs` 已各 67/67 通过，Firefox `firefox-adapter.test.mjs` 30/30 通过，`acceptance_strict` 真实 Chrome fixture 15/15 通过（V）；适配器协议仍缺少命中测试；适配器 Job 只有 kill-on-close，无内存/进程数限制；Node 适配器可被受信代码/同用户进程替换（无哈希）；旧 adapter 无 `caps.ops`/metadata 走兼容路径 | 将已通过的 Chrome/Edge adapter E2E 纳入 Windows CI；增加恶意适配器 fuzz/畸形 NDJSON/超大/重复 id/慢滴回复测试；`caps.ops` 缺失时默认收紧（需评审兼容性）；验证断流后释放队列与 `input.release_failed` 的真实物理效果 | P1 |
| T05 | 路径/符号链接/origin/userinfo：配置/部署根/暂存目录/`v<id>` 被 junction 或低 IL 进程替换；userinfo 伪装；跨源/同源旧页；重定向（Z0/Z1/Z4/Z5/Z8） | S02 userinfo、S03 IP/localhost、S04 端口、S07 仿冒/punycode、S08 模糊 URL、S14 跨源、S15 同源旧场景、S13 必须携带 scene_url；`redact_url` 去 userinfo/凭据参数；部署用 fresh 目录（`create` 不覆盖已有）、目录句柄禁止共享删除、清理权一次性；独立 `v<id>` 不跟随已有目录；AppContainer 仅授权 binary/cwd；`security` 75 passed（V，URL/userinfo/模糊 URL）；`managed_lifecycle` 的 foreign 目录保留/占用测试（R/N） | 同用户低 IL 进程可写 Low 目录造成 staging/`v<id>` TOCTOU（文档已披露）；`native::compile_async` 公开无沙箱路径；`resolve(PATH)` 编译器无哈希；配置/密钥文件路径由操作者负责，无路径越界沙箱；Windows reparse point/junction 处理未专门测试；URL 规则依赖适配器上报 scene URL；`allowed_hosts` 默认空；无公网后缀表/合法 IDN 被误拦；纯坐标/关闭 S23 时无身份 | 暂存/output 使用句柄相对打开/禁止 reparse（`FILE_FLAG_OPEN_REPARSE_POINT`/`CreateFile2` 类）与目录 ACL 检查的负例测试；固定编译器路径/哈希（先与工具链分发一起设计）；把 `compile_async` 标记 deprecated/私有或加 compile-time 禁止未审阅调用；增加真实 junction/symlink TOCTOU 竞态测试（仅受控 fixture） | P1 |
| T06 | 面板/operator loopback：跨源网页发 estop、DNS rebinding、本机进程读 raw 数据/滥用 operator token、慢滴/连接耗尽、迟到 Host poll 重复处理（Z9） | panel：仅回环、Host 头、`X-HRt-Estop`、无 CORS、CSP、独立控制槽、绝对 drain、每连接 deadline；默认白名单；operator：peer/Host/无 Origin/双头/Bearer 常量时间、封闭 JSON、读取阶段单一绝对 3 s 期限、5 s 回复等待/3 s 写超时（Host 接手后等待权威响应）、≤32 headers/4096 bytes、≤16 连接/≤32 队列、CAS、token 不进日志、能力撤销/缓冲覆写；`obs panel` 20 passed（V）；`any_operator_control` 13 passed（V） | 面板无鉴权：同用户进程可读 `raw=1`、发 `/estop`（带自定义头）；operator token 文件 ACL/轮换是部署责任；无 TLS（回环明文）；worker 层拒绝不写 operator 审计；真实浏览器跨源/预检测试在 Node panel 测试覆盖（V）但无真实 Chrome 攻击测试；面板只读+estop 不代表无信息泄漏（raw）；`operator.access` 非独立 durable 账本 | 面板增加本地认证 token 或仅 Unix socket/命名管道+ACL（需设计）；把 raw=1 拆成显式操作者模式并审计；对 loopback 端口绑定/文件 ACL 做安装检查（Windows 命名的 pipe ACL 测试）；补真实浏览器跨源 preflight/Origin 负例 | P1 |
| T07 | 密钥/token 泄漏：模型 key、operator token、URL 凭据进入日志/JSONL/面板/适配器环境/子进程/错误；TLS 中间人/端点误配（Z0/Z1/Z5/Z6/Z8/Z9） | key 只从 `key_env`/`key_file` 读一次；`key_env` 在起线程/子进程前从宿主环境删除；stdio/browser 适配器环境仅允许白名单变量；`HttpTransport`/`HttpRequest` Debug `<redacted>`、错误片段替换；端点必须 https（回环例外）、不重定向；传输层 SSE 上限；`host_process` 的 key 不进进程/适配器环境测试（R）；`any_operator_control` token 不泄漏（V）；journal/audit 白名单不含 key（V） | JSONL/`raw=1` 无模式脱敏；生产事件可带原始页面/工具文本；已提交模型文本回传（#482）同样未经模式脱敏，调用方须按不可信数据校验；`redact*` 仅库/测试未接生产；模型输入/归档无模式脱敏；环境变量白名单外的 OS/进程内存/崩溃转储/页面文件/备份不由实现保护；TLS 无 pinning；`ureq` 真实请求未测；配置文件/脚本路径本身会被 JSONL/面板记录（不是 key 但可能是私密路径）；operator token 覆写仅尽力而为 | 在事件生产者出口做字段级白名单/敏感字段拒绝（失败即拒绝事件或替换）而不是依赖约定；增加 canary 端到端测试（页面含假 key→JSONL/panel raw/模型请求/审计）标出未覆盖面；让 JSONL 可选脱敏或显式 `sensitive:true` 标记；记录 key 文件 ACL/权限校验并在启动时警告 | P0（就脱敏声明而言） |
| T08 | 同用户本地进程：读 archive/checkpoint/JSONL/token/key 文件、访问回环、调试/注入适配器或 `TrustedLowIntegrity` worker、篡改 Low staging（Z10） | **没有隔离**（此区域不是安全边界）；OS 账户 ACL；AppContainer worker 是唯一更严格候选（SID+token+mitigations+Job），但只用于已审阅源码且正例未完成 | archive 明文 SQLite/ACL 应用层；JSONL/checkpoint 默认文件权限继承目录；面板无鉴权；operator token 文件可读即可用；Low IL 只限制向上写、不限制读；编译器同用户读取；`TrustedLowIntegrity`/适配器/进程内程序都可被同用户进程影响；D6 未接线 | 在安装/文档中明确要求私有目录 ACL（用户专属）、token 文件 ACL、禁止共享/公开运行；为敏感 local 文件提供启动时 DACL 检查/警告（不自动改）；AppContainer 正例/负例和 x64/ARM64 矩阵验收；同用户篡改 staging/v<id> 的受控 TOCTOU 回归 | P1 |
| T09 | 资源耗尽 / 取消竞态：恶意模型/页面/适配器/受信程序制造无限输出、连接慢滴、队列/内存/CPU 风暴、取消与迟到回复、超时后接管、重复票据（Z1–Z9） | 模型/SSE/NDJSON 字节上限、事件队列/总线有界、工具/动作上限、payload budget、准入/RPM/并发；operator 读取阶段 3 s 绝对期限/5 s 回复等待/3 s 写超时/16 连接/CAS；panel 独立控制槽/绝对 drain；watchdog/挂起检测/调用隔离；托管 CPU/内存/输出/编译配额；程序池上限与 `no program thread`；取消令牌/票据一次性/迟到回复丢弃；`any_operator_control` 13 passed（V，slow drip/容量/CAS）；`host_bridge` 36 passed（V，取消/超时/迟到/重复）；`security`/`node` 测试（V） | 进程内受信程序/宏可直接调用 OS 或陷入计算（协作取消不返回→`detached`）；Job 配额依赖宿主按时 `pump`；适配器/Node 子进程 Job 无内存/进程上限；页面/浏览器可占 CPU/内存；面板/operator 之外的本地连接（stdio stderr 日志转发、audit journal 同步观察者慢盘阻塞 emit）可拖慢 Host；真实网络/浏览器未压测；资源上限不是全局公平性保证（`AGENTS.md` 不变量 5） | 对受信但可能失控的适配器/Worker 加 Job 内存/CPU/进程上限；把慢盘 audit journal 写入移出关键路径或显式限时（同步观察者在 emit 内追加，慢盘会增加 emit 延迟；JSONL 已是后台队列，满载丢事件有计数）；为模型/工具洪水增加端到端配额测试；真实浏览器/网络下的取消/断流竞态；压力下验证 no-spin/延迟 | P1 |
| T10 | Windows FFI/架构/版本：SID/句柄生命周期、指针/对齐、mitigation/权限基线随 OS/架构变化、旧系统缺 API、x86/ARM64 差异、dynamic FFI（Z4） | `windows-sys 0.61.2` 仅声明所需 features；句柄由 `OwnedHandle`/`Drop` 拥有；`Suspended`/`IsolatedWorker` 终止+等待；`Attributes` 删除；Job kill-on-close；`Observe/verify_launch_facts` 失败不 ResumeThread 且不降级；`native` 失败即 Err；`wait.rs` high-res timer fallback；`launch_facts` 25 passed（V）；详见 §5 | 真实 AppContainer 正向验收未完成；仅在 Windows 11 build 26300 ARM64 实测/文档基线；x64/x86/旧版未验证；`#[cfg(windows)]` 编译门不证明运行时 API 存在；`dynamic_code`/`strict_handle` 等位语义和默认特权可能随版本变化→误拒（不误放，但可用性）；D6 零特权白名单与 S1 白名单基线不一致（D6 要求 0 启用特权，S1 允许 SeChangeNotifyPrivilege）；部分 `unsafe`（Pixels Send/Sync、raw FFI）依赖不变式/代码审查而非编译器/OS 证明；未做 fuzz/故障注入 | 保留 fail-closed 白名单，禁止为了兼容而放宽；按 OS build/arch 维护带证据的基线表并在不匹配时明确诊断；CI 矩阵至少 Win11 x64 + ARM64（非提升宿主）；为 AppContainer 失败路径注入负例（mismatch→未 resume、进程终止、无 fallback）；对 `unsafe` 块写 SAFETY 不变量并加 Miri/loom 不可行时改用受控句柄封装；评审新增 windows-sys feature | P0（若对外宣称 AppContainer 运行隔离） |

### 4.1 威胁目录补充：安全相关 STRIDE 覆盖

- **Spoofing（身份伪造）**：适配器/scene 事实受信假设（T02/T05）；operator Bearer+capability+peer 校验（T06）；AppContainer SID 精确匹配（T10）；bot 页面/模型伪造身份只按数据角色处理（`classify_origin` 未接线，T01）。
- **Tampering（篡改）**：checkpoint/journal/archive 未加密钥哈希（T03）；Low staging TOCTOU（T05）；同用户进程（T08）；已发生物理动作不可回滚（I7）。
- **Repudiation（抵赖）**：operator 审计走既有 bus/AuditIndex；无独立 durable operator 账本（T06）；journal 可被有写权限者重写（T03）；JSONL 可轮转/丢（T07）。
- **Information disclosure（信息泄漏）**：JSONL/面板 raw/归档/模型请求/错误（T07）；同用户读取（T08）；redaction 启发式（T07）；AppContainer 之外的 worker 可读同用户文件（T08）。
- **Denial of service（拒绝服务）**：资源上限不均、受信程序/适配器可失控（T09）；面板/operator 本地 DoS 有界（V）；模型/页面洪水靠预算/上限，非公平性保证（T09）。
- **Elevation of privilege（提权）**：模型/页面通过能力位、`tg`、guard、权限交集拦截（T01）；AppContainer 逃逸尝试有既有 fixture/测试（R/N，文档记录提升管理员宿主下被拒）；同用户低 IL→Medium 写被 Low label 阻止，但读不受限（T08）。

## 5. Windows FFI / 版本 / 架构风险

### 5.1 模块与平台矩阵

| 模块/功能 | 平台门控与依赖 | 证据/备注 |
|---|---|---|
| `kernel/src/isolation.rs`（AppContainer/Low IL worker、Job、token/SID/ACL、launch facts 采集） | `#[cfg(windows)]`，`windows-sys` features：Foundation、Threading、Security、Security_Isolation、Security_Authorization、Diagnostics_ToolHelp、JobObjects、Pipes、Memory | 仅 Windows 编译；`launch_facts.rs` 纯谓词 25 单测 V；真实 worker 验收 N |
| `kernel/src/managed.rs`（Deployer） | `#[cfg(windows)]`（lib.rs） | 依赖 rustc/clang++ 在 PATH；`ManagedRunner` 在 host/program.rs `#[cfg(windows)]` |
| `kernel/src/native.rs`（confined compiler、SHA-256、Low label） | Windows 分支 `#[cfg(windows)]`；非 Windows `compile_confined` 实现不同 | Windows 上 `compile_confined`→Low IL token+Job；`compile_async` 遗留无沙箱 API |
| `kernel/src/frames.rs`、`frames/program_roi.rs`、`frames/reserve.rs`（页面文件映射、ROI 句柄复制/缓存） | `#[cfg(windows)] mod win`、`RemoteFrame`；非 Windows 仅本地帧 | `Pixels` raw 指针 + `unsafe impl Send/Sync`；长度 checked_mul；`DuplicateHandle` 只读；`managed_roi.rs` 向受信 worker 注入 raw kernel32 FFI |
| `kernel/src/wait.rs` | `#[cfg(windows)] mod win`（手写 kernel32 声明）；其它平台条件变量 | 高分辨率 timer 失败回退普通 waitable timer；句柄整数值；`Drop` CloseHandle |
| `kernel/src/adapter/stdio/windows.rs` | Windows 分支：设备进程 Job + Toolhelp 线程恢复 | `CREATE_SUSPENDED`→Job→唯一线程 resume；Job 仅 kill-on-close |
| `kernel/src/checkpoint.rs::process_alive` | `#[cfg(windows)]` | OpenProcess/GetExitCodeProcess/CloseHandle；错误保守视为存活 |
| `kernel/src/operator.rs` | 跨平台；`unsafe` 仅 volatile 缓冲清零 | 不是 FFI；尽力而为，不承诺清除 OS/分配器/传输副本 |
| `kernel/src/obs/panel.rs`、`audit_index.rs` 等 `unsafe` 关键字出现处 | 字符串/注释（CSP `unsafe-inline`、文字）非 FFI | 审查时需区分，不要误计为 unsafe 代码 |
| `kernel/examples/workers/escape_attempt.rs`、`kernel/tests/isolation_untrusted.rs` | 受控测试夹具；多项 `#[ignore]`/依赖预编译二进制 | 不是生产暴露面；本轮未运行真实攻击尝试 |

### 5.2 FFI 点、用途与句柄生命周期（代码审查）

| 文件/函数 | Win32 调用/API 面 | 句柄/内存生命周期与失败路径 | 主要风险与观察 |
|---|---|---|---|
| `isolation.rs` `Container::create/grant/Drop`（`311-416,472-482`） | `CreateAppContainerProfile`、`DeriveAppContainerSidFromAppContainerName`、`ConvertSidToStringSidW`、`GetNamedSecurityInfoW`、`SetEntriesInAclW`、`SetNamedSecurityInfoW`、`DeleteAppContainerProfile`、`FreeSid`、`LocalFree` | 注册名/SID 由 `Container` 拥有；失败 `?` 返回后局部 `OwnedHandle`/`sd`/`acl` 释放；`Container::drop` 先删 profile 再 `FreeSid`；`sid` 存 `usize` 仅为 `Send` | 若 profile 创建成功而后续失败，Drop 仍清理；`SetEntriesInAclW` 失败时 `sd` 已释放、`acl` 未分配；`grant_sid` 只改 DACL，不改 owner；`TRUSTEE_W.ptstrName` 指向 SID 有效；`LocalFree(sid)` 在 SetTokenInformation 后调用 |
| `isolation.rs` `Job`（`495-631`） | `CreateJobObjectW`、`SetInformationJobObject`、`AssignProcessToJobObject`、`TerminateJobObject`、`QueryInformationJobObject`、`IsProcessInJob` | 返回句柄立即装入 `OwnedHandle`；`SetInformationJobObject` 失败则关闭 Job；`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 始终设置；single_process 时 `ACTIVE_PROCESS=1`；内存/CPU 限额精确匹配验证 | 不支持 breakaway；kill-on-close 依赖句柄最终关闭（`OwnedHandle` + `IsolatedWorker` Drop）；`facts` 返回精确 LimitFlags，避免额外标志；Job 失败即错误 |
| `isolation.rs` `Suspended`/`observe_launch_facts`/`IsolatedWorker`（`917-1016,1158-1434`） | `CreateProcessW`/`CreateProcessAsUserW`、`CreateRestrictedToken`、`ConvertStringSidToSidW`、`SetTokenInformation`、`UpdateProcThreadAttribute`、`InitializeProcThreadAttributeList`、`DeleteProcThreadAttributeList`、`CreatePipe`、`SetHandleInformation`、`OpenProcessToken`、`GetTokenInformation`、`GetProcessMitigationPolicy`、`GetProcessDEPPolicy`、`ResumeThread`、`TerminateProcess`、`WaitForSingleObject`、`CloseHandle`（经 OwnedHandle） | `Suspended` 持 process/thread `OwnedHandle`；任意错误/谓词不符在 `ResumeThread` 前显式终止+等待（上限 2 s），`Drop` 作最后兜底；`Attributes` 在创建调用后仍存活；`SECURITY_CAPABILITIES` 指向同一 `Container`，无 capability；`handles` 只含 pipe 两端；token 查询失败返回 Err、不默认安全值 | **核心保证**：真实 facts 只在 `ResumeThread` 前采集/比较；不匹配终止且无 Low IL fallback。残余：终检是时间点检查、不持续复查；不枚举嵌套 Job；未在 x64/旧版验证；真实正例未跑 |
| `isolation.rs` token queries（`652-905`） | `OpenProcessToken`、`GetTokenInformation`（IsAppContainer/SID/Integrity/Groups/Privileges+LookupPrivilegeNameW/Capabilities）、`GetLengthSid` | 首次查询取长度，分配缓冲后重查；组/特权/capability 截断或解析失败返回 Err；`raw` 句柄转 `OwnedHandle` 后关闭 | 依赖 SID 严格解析（`launch_facts.rs`）；特权计数需等于解析数；字符串 SID 校验/去空白规则需保持 |
| `launch_facts.rs` `verify_launch_facts`（`515+`） | 纯谓词，无 OS 调用 | 输入为 launch 刚采集的 facts；`step()` 按首个失败字段返回 | 基线：Windows 11 build 26300 ARM64；AppContainer 允许 `SeChangeNotifyPrivilege` 启用+`SeIncreaseWorkingSetPrivilege` 禁用，拒绝其他特权；D6 要求零启用特权，S1 白名单与 D6 有意不同（文档披露）；`dynamic_code & 0x7 == 0x1`；`strict_handle=3`/`dep=3` 实测值允许；高权组采用定向拒绝名单而非完整白名单；EmS 未加 `CHILD_PROCESS_POLICY` 是已知 host 兼容 workaround（注释）；新 OS/架构若出现不同默认组/特权/mitigation 位→fail-closed 误拒；不得放宽基线；需要按 OS build 记录实测证据表 |
| `native.rs` `compile_confined`/`spawn_confined`/`create`（`132-155,333-360,788-970`） | `OpenProcessToken`、`CreateRestrictedToken`、`ConvertStringSidToSidW`、`SetTokenInformation`、`LocalFree`、`InitializeProcThreadAttributeList`、`UpdateProcThreadAttribute(HANDLE_LIST)`、`CreateProcessAsUserW`、`CreateProcessW`、`AssignProcessToJobObject`、`ResumeThread`、`TerminateProcess`、`WaitForSingleObject`、`PeekNamedPipe`（managed.rs） | token/`label_sid` 局部持有并清理；进程/线程 `OwnedHandle`；Job 生命周期由调用方/Deployer 持有；错误路径终止编译器并等 Job 清空（上限 2 s）+清理目录；只对 fresh 目录设 Low label（`has_build_label`/`label_low_mandatory`） | 编译器程序从 PATH `resolve` 全路径但**未固定哈希**；环境白名单；`SetHandleInformation` 允许两个 pipe 端继承；不继承宿主其他句柄；`compile_async` 公开无沙箱 API；`LocalFree`/`SetTokenInformation` 顺序需保持；x64/ARM64 编译未分别跑 |
| `frames.rs` `Pixels`/`RemoteFrame`/`duplicate_frame`（`364-423`、`426`、`574+`） | `CreateFileMappingW`、`MapViewOfFile`、`UnmapViewOfFile`、`DuplicateHandle(FILE_MAP_READ)` | `Pixels` 持 mapping `OwnedHandle`+`NonNull<u8>`+len；`Drop` 取消映射（随后 OwnedHandle 关闭）；`RemoteFrame` 由 worker 持有复制句柄；`len` 由 checked 乘法/尺寸检查给出 | `unsafe impl Send/Sync` 依赖“只读共享、host 写仅经独占槽”的不变式；`from_raw_parts` 长度/对齐由 API 返回值与长度保证；worker 违约不解除映射需票据不匹配停版本；`DuplicateHandle` 失败返回错误；句柄仅只读 |
| `managed_roi.rs`（注入 worker 源码） | 手写 `#[link(name="kernel32")] unsafe extern`：`MapViewOfFile`、`UnmapViewOfFile`、`CloseHandle` | worker 只按宿主 ROI1 行中的 handle/尺寸映射；按文档先 unmap+close 再回执；票据不匹配/重复停版本 | raw ABI 仅面向已审阅 worker；恶意 worker 可忽略约定/越界读自身映射；输入句柄/尺寸来自受信 host；只读 `FILE_MAP_READ`；不适用于 untrusted |
| `wait.rs` Win32 backend（`433-603`） | 手写 kernel32：`CreateWaitableTimerExW`、`SetWaitableTimer`、`CancelWaitableTimer`、`CreateSemaphoreW`、`ReleaseSemaphore`、`WaitForMultipleObjects`、`CloseHandle` | timer/semaphore 以 `usize` 存储、`Native::Drop` 各关闭一次；创建失败回退；`WaitForMultipleObjects` 超时用 backstop | 创建失败时关闭已建句柄；`ReleaseSemaphore` 每 waiter 1 单位；相对 due time 用负数避免墙钟；`MAX_UNITS` 1 小时夹紧；`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` 旧系统自动回退 |
| `adapter/stdio/windows.rs` `DeviceTree`（`15-140`） | `CreateEventW`、`SetEvent`、`WaitForMultipleObjects`、`CreateToolhelp32Snapshot`、`Thread32First/Next`、`OpenThread`、`ResumeThread`、Job | Job 先建、子进程 `CREATE_SUSPENDED`→`AssignProcessToJobObject`→通过句柄恢复唯一初始线程；失败 kill+wait；reaper 等进程退出或 closing event | 通过 Toolhelp 找 PID 下的线程并校验唯一；不按进程名选择；`Job::new(None,false)` **无内存/CPU/进程数上限**（仅 kill-on-close）；设备在 `hello` 前创建的 helper 被 Job 拥有；不能用于不受信设备（文档） |
| `operator.rs`（`61-79`） | 无 Win32 API；`std::ptr::write_volatile` 清 token 缓冲/Authorization | 胶囊函数显式清零 capacity+`set_len(0)`；错误文本不包含 token | 尽力而为：不承诺清除内核/分配器/传输/崩溃转储副本；不是硬件级擦除 |
| `checkpoint.rs::process_alive`（`1200-1225`） | `OpenProcess`、`GetExitCodeProcess`、`CloseHandle` | 打开失败时 `ERROR_INVALID_PARAMETER` 判不存在，其他错误判存活（保守）；成功则查询后关闭；查询失败返回 None | 用于回收/清理判断；保守保留残留而不是猜测；不用于安全认证 |
| `managed.rs` `read_ready`（`69-100`） | `PeekNamedPipe` | 只读可用字节数；短睡轮询 1 ms、受 timeout/取消中断 | 用于读取线程/握手；失败返回 IO 错误；不参与权限判定 |

### 5.3 对齐、指针与 unsafe 不变式审查

- **属性列表**：`storage: Vec<usize>` 长度按 `bytes.div_ceil(size_of::<usize>())` 分配，足以提供 `InitializeProcThreadAttributeList` 的字节数和对齐；`ptr` 传入后 `Attributes` 在 `CreateProcess*` 之后才 Drop。`SECURITY_CAPABILITIES` 的 `AppContainerSid` 指向同一 `Container` 拥有的 SID，该 `Container` 在 `worker` 生命周期内保留；无 capability 指针。`MITIGATION_POLICY` 指向局部 `u64`，在调用期间有效。`HANDLE_LIST` 指向局部 `[HANDLE;2]` 数组且两 handle 均为继承端。
- **SID/ACL 分配**：`ConvertSidToStringSidW`/`ConvertStringSecurityDescriptorToSecurityDescriptorW` 返回 LocalAlloc 缓冲，`LocalFree` 均在成功/失败路径执行；`SetEntriesInAclW` 产生的 ACL `LocalFree` 在 `SetNamedSecurityInfoW` 后；`SetTokenInformation(TokenIntegrityLevel)` 的 length 为 `size_of::<TOKEN_MANDATORY_LABEL>() + GetLengthSid(sid)`；均在调用后释放 SID。
- **帧映射**：`Pixels::new` 接收 checked 长度；`read`/`write` 的 `from_raw_parts` 以 mapping 长度构造；`Send/Sync` 仅因“mapping 只读共享、写仅独占”被声明，需保持调用方不制造可变别名；`UnmapViewOfFile` 先于 mapping handle 关闭（字段 drop 顺序：`Drop::drop` 执行取消映射，然后 `handle` 关闭）。
- **等待句柄**：句柄以 `usize` 存于 `Send+Sync` 结构，仅在 `Native` 内使用并 Drop 关闭；`timer`/`semaphore` 都非继承、未命名；`WaitForMultipleObjects` 的数组生命周期覆盖调用。
- **未用编译器证明的项**：所有 `unsafe` 块依赖 SAFETY 注释与代码审查，未做 Miri（Win32 FFI 无法 Miri）/故障注入；指针/长度关系依赖 `OwnedHandle`/`Vec`/checked math；新增 FFI 必须附 SAFETY、失败路径和负例测试。

### 5.4 版本与架构差异风险

- **已验证基线**：文档实测基线为 Windows 11 build 26300 ARM64；本轮环境同（Windows 10.0.26300、Arm64、rustc `aarch64-pc-windows-gnullvm`）。`launch_facts` 的 AppContainer 白名单（特权/组/mitigation 位）来自该基线。**x64、x86、Windows 10/较旧 build 均未验证**。
- **失败方向**：基线不符会更可能**误拒**（fail-closed）而不是误放；这是可接受的保守性，但会造成可用性故障。不得为了兼容 x64/旧系统而放宽白名单，应新增按 OS build/arch 分组的实测基线并输出明确诊断。
- **API 存在性**：`#[cfg(windows)]` 只在编译时决定，运行时 API 可用性需处理：高分辨率 waitable timer 在 Win10 1803+ 才支持（`wait.rs` 回退普通定时器，`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION=0x2`）；AppContainer API 需要 Windows 8/Server 2012+（当前未在旧系统实测）；`PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY`/`SECURITY_CAPABILITIES` 的字段皆由 windows-sys 提供，`windows-sys` 版本 0.61.2 锁定；新增 API 需显式增加 feature。
- **轻量/无默认特性目标**：`--no-default-features` 不在受支持 alpha 内；`windows-sys`/isolation/managed 仍只在 Windows 编译，但依赖 feature 组合（sqlite/browser-host）可能改变可用路径；未跑该矩阵。
- **D6 与 S1 的差异**：D6 `SandboxFacts` 要求零启用特权；S1 启动终检白名单允许 `SeChangeNotifyPrivilege`（启用）和 `SeIncreaseWorkingSetPrivilege`（禁用）这两项。文档明确这是有意分层：S1 不接入 D6 attestation；未来若把 S1 观察接入 D6 必须先解决基线差异并重新评审，不能直接放宽 D6。
- **x86/ARM64 指针**：句柄 `usize` 强转在 32/64 位均指针大小；`size_of::<usize>()` 计算属性存储；`MapViewOfFile` 的 handle 参数在当前声明为 `usize` 而非 `*mut c_void`（`managed_roi.rs`）——在 ABI 上 HANDLE 为指针同宽，但这是受信 worker 的源码级声明；若未来面向非 Windows ABI/shared 映射则需重审。
- **动态 FFI/依赖**：`windows-sys` 是静态绑定；`kernel32` 手写 extern 仅 `wait.rs`/`managed_roi.rs`；无运行时 `LoadLibrary`/`GetProcAddress` 解析。实际风险是 API 语义/结构布局/默认值随 Windows 版本变化，而非符号解析。

### 5.5 保守默认与释放策略建议

1. **保持 launch 前终检**：任何新 profile/新 mitigation/新 Job 限制都必须从当前进程/Job 实际采集并比较；查询失败不默认为安全值。
2. **句柄/资源释放顺序**：先终止并等待进程（有界）→ 关闭 Job（kill-on-close 兜底）→ 删除 AppContainer profile/释放 SID；`Suspended`/`Attributes`/`OwnedHandle` 的 Drop 兜底不可移除。
3. **不降级**：AppContainer 创建失败、事实不符、SID/特权/Job 不匹配直接失败；不得回退到 Low IL/普通令牌；`Untrusted` 不开放，直到 D6 B1–B5 与真实验收完成。
4. **OS 版本/架构矩阵**：为每类支持声明跑非提升宿主 AppContainer 正例+负例（x64、ARM64；Win11 26300+；如声明旧版则增加对应 build）；记录 token/mitigation/Job 实测值并对基线变更报警。
5. **目录安全**：部署根/暂存/`v<id>` 用用户私有 ACL；只对本次新建目录降 Low label；使用句柄相对/禁止 reparse 的创建方式降低同用户 junction/TOCTOU；不要将 `compile_async` 暴露给未审阅调用。
6. **审计新增 FFI**：每个 `unsafe` 块附 SAFETY；新增 API 需失败路径测试和（可行时）fuzz/故障注入；不要把字符串/注释中的 `unsafe` 当成代码；定期用 grep 审计 `#[cfg(windows)]`/`unsafe`/`windows_sys` 清单与本文档 §5.2 对齐。

## 6. 安全契约可验证 checklist（供后续 PR 逐项销账）

每条要求：**保持项** + **证据/命令或文件** + **当前状态**。PR 合并前至少保证未降低状态；标记 N 的条目不得被文档写成已完成。禁止通过放宽断言/时限/白名单来变绿。

以下 `cargo test` 命令在 `kernel/` 目录执行（或从仓库根加 `--manifest-path kernel/Cargo.toml`）；`node --test` 在仓库根执行。

### 6.1 已在本轮实跑的契约（V）

- [ ] **C01 安全引擎默认最小授权，规则/默认值与文档一致。** 证据：`cargo test --offline --test security` 75 passed（#581 合入后；基线 `1cdec06b` 当轮为 70 passed）；`default_policy_is_least_privilege_and_serializable`、`documentation_lists_every_rule_with_its_default`；`kernel/src/security/policy.rs`。状态：V（基线 `1cdec06b`；计数按 #581 同步）。
- [ ] **C02 钓鱼 URL/userinfo/IP/端口/仿冒/模糊 URL/凭据清理。** 证据：`security.rs` 的 `http_downgrade_is_denied`、`userinfo_disguise_is_denied`、`address_literals_are_denied`、`lookalike_domains_are_denied`、`ambiguous_urls_are_denied`、`redacted_urls_lose_their_credentials` 等（75 passed）。状态：V。
- [ ] **C03 场景身份：epoch/revision/导航/跨源/对话框/前台可见。** 证据：`security.rs` 的 `epoch_and_revision_must_match`、`script_navigation_invalidates_an_old_effect`、`cross_origin_jump_invalidates_an_old_effect`、`same_origin_navigation_invalidates_an_old_effect`、`dialog_blocks_effects`、`scene_must_be_foreground_and_visible`（V）；适配器同 URL reload 在 Node `adapter-scene`（V）。状态：V（规则层与无浏览器场景）；Chrome/Edge adapter E2E 67/67、Firefox adapter 30/30，acceptance_strict 15/15 V。
- [ ] **C04 伪按钮/目标身份/命中/密码框/文件选择/下载/不可逆确认。** 证据：`security.rs` 的 `overlay_intercepting_a_click_is_denied`、`replaced_or_hidden_target_is_denied`、`element_click_without_a_hit_test_is_denied`、`click_naming_no_element_is_denied`、`writing_into_a_password_field_is_denied`、`file_chooser_is_denied`、`download_is_denied`、`irreversible_actions_need_confirmation` 等（V）。状态：V（规则层）；生产适配器无 HitTestHook 时默认拒绝元素绑定动作（R/N，见 T02）。
- [ ] **C05 审批绑定与策略收紧。** 证据：`confirmation_is_bound_to_one_effect`、`an_approval_never_overrides_a_deny_rule_or_a_tightened_policy`、`an_approval_is_bound_to_the_scene_url_and_request_generation`、`approval_digest_covers_the_drag_origin_and_destination`（V）；`host_bridge` 的 `a_drag_approval_binds_to_the_whole_action`、`an_approval_is_bound_to_the_original_effect_and_scene_revision`（V）。状态：V。
- [ ] **C06 提交点复查：拒绝/未批准/过期/守卫否决的效果零设备调用。** 证据：`host_bridge` 36 passed（`a_denied_or_unconfirmed_effect_never_reaches_the_device`、`a_stale_effect_and_a_vetoed_final_check_send_nothing`、`a_queued_effect_is_rechecked_against_the_changed_page_and_sends_nothing` 等）；`device_bridge.rs:1885-1931`。状态：V（Host 桥路径）；声明守卫路径 R。
- [ ] **C07 不确定不重放 / 断流三态。** 证据：`host_bridge` 的 `an_uncertain_receipt_is_never_replayed`、`a_closed_device_leaves_an_unanswered_effect_unknown`（V）；Node adapter-scene/desktop 的 estop/cancel/断流不重放（V）；真实 Chrome/Edge 各 67 passed、Firefox `firefox-adapter.test.mjs` 30 passed（V）；`acceptance_strict` 15/15 V；`recovery_process`（R）。状态：V（Host 桥、Node、真实浏览器适配器）；崩溃子进程恢复仍 N/R。
- [ ] **C08 撤权与急停清理。** 证据：`host_bridge` 的 `estop_cancels_what_has_not_started_and_releases_keys`、`an_adapter_estop_stops_the_host`、`the_stop_handle_is_the_third_estop_entry`、`a_rejected_hold_cannot_release_another_rounds_key`、`overlapping_holds_release_only_after_the_last_owner_leaves`（V）；`host_llm` 流中撤权/取消（R）；Chrome/Edge 各 67 passed、Firefox `firefox-adapter.test.mjs` 30 passed；`acceptance_strict` 已覆盖 held input/release/estop/shutdown（V）；`managed_lifecycle` 撤 RUN 终止（R/N）。状态：V（桥、停止入口、真实浏览器适配器）；真实 worker 释放仍 N/R。
- [ ] **C09 审计 journal 脱敏、哈希链与 fail-closed 读回。** 证据：`cargo test --offline --test durable_audit_journal` 11 passed（#465 合入后；基线 `1cdec06b` 当轮为 10 passed；V）；`audit_journal.rs:107-111,173`；`OBSERVABILITY.md`。状态：V（库）；CLI 进程测试 `audit_journal_cli`/`audit_journal_read_cli` R；journal 无认证/有写权限者可重算（残余，见 T03）。
- [ ] **C10 溯源查询白名单/ACL 边界。** 证据：`cargo test --offline --test provenance_query` 7 passed（V）；raw canary 不进入 trace；`trace_trusted` 仅受信嵌入 API。状态：V（本轮）；Archive 元数据 ACL 的完整矩阵 R。
- [ ] **C11 面板回环/默认视图/estop 协议。** 证据：`cargo test --offline --test obs panel` 20 passed（V，含 `panel_binds_loopback_only`、`panel_requires_a_loopback_host_header`、`panel_events_hide_raw_payloads_unless_asked`、`panel_estop_*`、慢滴/槽位）；Node `panel.test.mjs`（V）。状态：V；真实 Chrome 跨源攻击测试 N；同用户进程读取 raw/发 estop 不在防护范围（T06/T08）。
- [ ] **C12 operator 控制面鉴权/期限/封闭协议/CAS/token 不泄漏。** 证据：`cargo test --offline --test any_operator_control -- --test-threads=1` 13 passed（V，含真实 `hr-host --operator-harness --self-test` 进程、坏凭据/Host/Origin/schema、slow-drip 读取 3 s、16 连接 503、CAS 超时、token 不泄漏、32 headers 接受与 33 个/单行超长/总字节超 4096 的 header 拒绝、请求行 414）；`cargo test --offline --lib operator::tests` 1 passed（V，HANDLED 后继续等待权威响应并转发权威结果）；3 s 写超时仍只有代码审查（`operator.rs:1181`），标 R。状态：V（测试覆盖部分）/R（写超时未覆盖）；token 文件 ACL/轮换和同用户读文件 N/部署责任。
- [ ] **C13 不可信托管源码拒绝。** 证据：`cargo test --offline --test host_process untrusted`（`an_untrusted_managed_program_is_refused`，1 passed，V）；`managed_lifecycle::submission_is_validated_before_anything_is_written`（R/N）；`managed.rs` 先返回 `Reject::UntrustedSource` + （D6 `SandboxPolicy` 是未接线纯策略，F，不是当前拒绝证据）。状态：V（CLI/拒绝路径）；全量校验 R。
- [ ] **C14 启动事实终检纯谓词（AppContainer/Low IL 正负例、SID/特权/组/mitigation/Job）。** 证据：`cargo test --offline --lib launch_facts` 25 passed（V）。状态：V（纯谓词）；真实 OS 采集/启动正例 N（见 C21）。
- [ ] **C15 Node 场景/面板/合成桌面不变量。** 证据：`node --test browser/adapter-scene.test.mjs browser/panel.test.mjs desktop/adapter.test.mjs` 49 passed（V）；真实 Chrome/Edge 各 67 passed、Firefox `firefox-adapter.test.mjs` 30 passed；`acceptance_strict` 15 passed（V）。状态：V（Node、合成桌面和真实浏览器适配器）。

### 6.2 尚未实跑 / 必须由后续 PR 销账（R/N/F）

- [ ] **C16 契约唯一/调度唯一/时间注入（I1/I2/I5）全量套件。** 证据：`contract_*`、`triggers`、`harness*`、`host_loop`、`timing`、`wait`（R）。状态：R；需在受控 Windows CI 实跑并记录基线。
- [ ] **C17 帧龄/证据代次/场景失效在模型、程序、宏、委托全路径。** 证据：`candidate_source`、`host_llm` TTFa/age 用例、`host_preroll`、`host_program`（R，`TESTING.md` 列出）；`HOST.md` §5 证据门。状态：N/R；建议新增统一证据门端到端 canary（旧帧不能通过 Macro/LLM/roi relay 续命）。
- [ ] **C18 恢复不重放与真实子进程硬杀回归（基线 86 例；复核时 main（#494 后）90 例）。** 证据：`recovery_process` 系（R）；`recovery_hrhost`（R）；`recovery_operator_contract` 4/4 passed；`recovery_integrated`/`recovery_p05_credentials`/`recovery_scripted`（R）。状态：N（本轮未跑完整）；必须有真实崩溃注入证据才可在 PR 声明。
- [ ] **C19 Archive ACL / content classes / item labels / SQL Principal 强制。** 证据：`context_acl`、`archive_host`、`content_classes`、`item_mixed_privacy`、`item_label_recovery`（R）；`CONTEXT-ACL.md`。状态：R；本轮未跑，不能宣称“数据隔离已验证”。
- [ ] **C20 托管生命周期（编译约束、哈希、切换/回滚、崩溃、超时、配额、ROI、CALL1）。** 证据：`managed_lifecycle`、`host_program` 的 Windows worker 用例（R/N，`MANAGED.md` §9 列出 29+ 条）；本轮未跑真实 worker/编译器；依赖 rustc/clang++。状态：N。
- [ ] **C21 真实 AppContainer 正向/负向验收与 x64/ARM64/OS 版本矩阵。** 证据：`isolation_untrusted` 的 `app_container_fact_check_accepts_a_real_token`（ignored，需非提升宿主）、`trusted_low_integrity_fact_check_accepts_prebuilt_binary` 等（R/N）；`MANAGED.md` §12.4 明言真实正例/负例尚未完成，提升管理员宿主实测被 fail-closed；本轮未跑。状态：N。**未销账前禁止宣称 AppContainer 运行隔离/不可信代码隔离完成。**
- [ ] **C22 压缩目录/同用户 TOCTOU/符号链接/重解析点。** 证据：`managed_lifecycle` 的 foreign 目录/清理用例、`native.rs` boundary tests（R/N）；`MANAGED.md` §4 残余披露。状态：N；需真实 junction/TOCTOU 受控回归（不得做未授权攻击）。
- [ ] **C23 真实浏览器 E2E（Chrome/Edge Playwright）与真实网络 Provider。** 证据：真实 Chrome/Edge 的 `browser/adapter.test.mjs` 各 67 passed/0 failed/0 skipped，Firefox `firefox-adapter.test.mjs` 30 passed/0 failed/0 skipped；`acceptance_strict` 15 passed/0 failed（V，隔离临时目录与本地 fixture）；`kernel/tests/fixtures/chrome*.rs`、`transport.rs`、`http_image_delivery`、`host_process` 浏览器用例仍 N/R，真实网络 Provider 未验证。状态：部分 V（浏览器 adapter）；Provider 与 hr-host/fixture 集成仍 N/R。
- [ ] **C24 真实 `hr-host` 进程 e2e 与恢复只读契约。** 证据：`host_process` 其余 41 个过滤项、`recovery_hrhost`、`recovery_operator_contract` 4 passed/0 failed；`any_operator_control` 中真实 `hr-host --operator-harness --self-test` 已 V。状态：部分 V、其余 N/R。
- [ ] **C25 配置/密钥处理：未知字段/重复键、`key_env` 删除、适配器环境、错误不回显。** 证据：`host_process` 的 `a_model_key_never_leaves_the_process`、`a_model_key_is_not_in_the_adapter_environment`、配置校验用例（R）；`CONFIG.md` §4、`host/config.rs`。状态：R；建议 CI 必跑且加 JSONL/panel raw canary（页面文本含假 key）。

### 6.3 明确缺口与建议新增测试（F）

- [ ] **G1（P0）`classify_origin` 接线或修正文档。** 当前只有库+测试；建议在模型组装/工具结果/SQL/程序输出处标注来源（`role=data` + 标签）并加生产路径测试：注入文本不改变角色/不授权；若选择不接线，则修正 `SECURITY.md` 威胁表与 §7，不得把它列为防线。
- [ ] **G2（P0）`.redacted()` 接线或撤回过宽声明。** 增加生产调用点/出口白名单测试，至少覆盖事件发射、JSONL、panel raw、模型请求；否则将 `SECURITY.md` §8 的“日志/归档/模型输入先脱敏”改为仅审计索引/journal/传输错误，并明确 JSONL/raw/归档为原始敏感面。
- [ ] **G3（P0）JSONL 敏感边界测试。** 构造带假 key、页面文本、配置 before/after 的合成事件，断言当前 JSONL/raw 的暴露面，并决定“自动脱敏/显式敏感标记/文档要求仅私有目录”之一；把测试加入常规套件。**进展（#582）**：`kernel/tests/obs.rs` 的 `jsonl_persists_sensitive_event_payloads_without_pattern_redaction` 已用真实 `JsonlSink` 断言当前 JSONL 原样保存合成假 key、密码、页面/模型文本与配置 before/after（obs 47 passed）；三种处置尚未决定，项保持未勾选。
- [ ] **G4（P1）覆盖 `classify_origin` 与 `.redacted()` 的 canary 不泄漏用例**（与 G1/G2 配套）。
- [ ] **G5（P1）AppContainer 真实非提升宿主正例 + 负例注入 + x64 矩阵**；失败时断言 `ResumeThread` 未调用、进程终止、无 fallback；保持白名单不放宽。
- [ ] **G6（P1）持久化联合篡改/重放测试：** archive+checkpoint 同步改写并重算 checksum、旧 checkpoint 回滚、Any 围栏清除、journal 截尾/重算哈希；确认仍 fail-closed（或记录已知边界）。
- [ ] **G7（P1）面板/operator 同用户与浏览器边界测试：** 真实 Chrome 跨源 preflight/Origin/Host 负例；命名管道/ACL 替代设计评审；面板 raw=1 显式操作者模式及审计。
- [ ] **G8（P1）真实浏览器完整 adapter E2E 纳入 Windows CI**（安装锁定 npm 依赖，使用临时 profile 与本地 fixture，不访问外网）。
- [ ] **G9（P1）适配器/Node 子进程 Job 资源上限**（内存/CPU/进程数）与失控退出测试；`compile_async` 公开无沙箱 API 的废弃/标记。
- [ ] **G10（P2）脱敏模式边界测试矩阵：** 非模式化 PII、URL 长随机串误伤、IDN/punycode、`file:` 只限 fixture、空 `allowed_hosts` 的策略陷阱（警告/审计）。**进展（#581）**：`kernel/tests/security.rs` 已新增 `redaction_does_not_recognize_unpatterned_personal_text`、`url_redaction_marks_token_shaped_values_and_keeps_ordinary_text`、`punycode_hosts_are_denied_unless_explicitly_allowed_and_unicode_patterns_are_rejected`、`allowing_the_file_scheme_still_rejects_a_hostless_local_path`、`a_non_empty_host_allowlist_rejects_other_hosts_and_normalizes_entries`（包含在 75 passed 中），记录非模式化 PII、URL 长串误伤、IDN/punycode、hostless `file:` 与空/非空 `allowed_hosts` 的当前行为；空 `allowed_hosts` 的警告/审计尚未实现，项保持未勾选。
- [ ] **G11（P1）模型/宏/程序全路径帧龄与证据代次统一门回归；** 现有文档测试名与新增用例都需在本规约登记。
- [ ] **G12（P2）`no-default-features` 与功能矩阵只在明确声明支持时纳入 CI；** 否则维持“不受支持 alpha”声明。

## 7. 参考索引（只读）

- 安全策略规则/脱敏：`docs/SECURITY.md`、`kernel/src/security/`、`kernel/tests/security.rs`
- 托管/沙箱与 D6 残余：`docs/MANAGED.md` §3/§10/§11/§12、`kernel/src/managed.rs`、`kernel/src/managed/sandbox.rs`、`kernel/src/isolation.rs`、`kernel/src/isolation/launch_facts.rs`
- 宿主提交点/设备桥/急停：`docs/HOST.md` §4/§7/§9、`kernel/src/host/device_bridge.rs`、`kernel/src/tools/guarded.rs`、`kernel/tests/host_bridge.rs`
- 适配协议与浏览器边界：`docs/ADAPTER-PROTOCOL.md`、`browser/adapter.mjs`、`kernel/tests/adapter.rs`、`browser/adapter-scene.test.mjs`
- 传输/密钥：`docs/TRANSPORT.md`、`docs/CONFIG.md` §4、`kernel/src/transport/`、`kernel/src/transport/ureq_backend.rs`
- 恢复/持久化：`docs/RECOVERY.md`、`docs/OBSERVABILITY.md`、`docs/ARCHIVE-HOST.md`、`docs/CONTEXT-ACL.md`、`docs/PROVENANCE.md`、`kernel/src/checkpoint.rs`、`kernel/src/host/audit_journal.rs`、`kernel/src/obs/sink.rs`
- 本地面板/operator：`docs/OBSERVABILITY.md` §7–§8、`docs/OPERATOR-CONTROL.md`、`docs/RUNBOOK.md` §4、`kernel/src/obs/panel.rs`、`kernel/src/operator.rs`
- 架构不变量：`docs/ARCHITECTURE.md` §1、`AGENTS.md`、`docs/TESTING.md`

本文不替代独立安全评审或渗透测试；它是第二阶段文档基线，以及后续 PR 的逐项销账清单。






