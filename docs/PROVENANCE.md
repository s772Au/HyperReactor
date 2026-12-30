# 溯源与来源查询（P06 / G-16）

本文说明下一波 P06（G-16）实现的可选只读 core 工具 `trace`、有界脱敏审计索引与权限边界。实现位置：`kernel/src/host/trace.rs`、`kernel/src/host/audit_index.rs`；正式入口测试 `kernel/tests/provenance_query.rs`。原典依据：A130 §五 who-created/who-can/trace/失败宏检索、U062、W-P1454、`design-gap-20261220.md` G-16（计划见 `NEXT-WAVE.md` §7）。

## 1. 启用、可见性与协议

- 默认配置 `audit.query_enabled=false`：不安装观察者、不保留审计记录，`trace` 不进入任何函数工具目录。
- 显式启用（`audit.query_enabled=true`）后 Host 安装有界索引，并把 `trace` 加入可选核心工具目录。`audit.capacity` 默认 4096，校验范围 1–65536；超过容量淘汰最旧记录，`dropped` 单调累加，不落盘。
- `trace` 仅 Functions 协议、且需要该轮实际核心菜单包含它：本 Trigger 的 `input.tools.core` 为 true、核心目录/过滤包含 `trace`。Compact/Symbols 没有函数目录，也没有文本快捷语法；伪造文本命令不会执行查询。`input.tools.core=false` 时即使手工构造名为 trace 的 FunctionArgsDone，也被 host 以 `trace rejected: the tool is not offered to this round` 拒绝。
- Ring 2 从不看见 `trace` schema（`core_tool_names_for` 移除；伪造调用以 `trace is not offered to Ring 2` 拒绝）。Ring 0 与 Ring 1 在宿主 opt-in 且菜单实际提供时可见；是否能看到某个目标的数据另由下述读权判定。工具 handler 与菜单使用同一 `Recipe::offers_trace` 规则，不靠隐藏 schema 冒充安全边界。
- 所有错误都是普通工具结果，不中止其他合法动作，不产生设备动作/模型请求/归档写事务。没有查询权限的模型只看到与无结果的统一拒绝，不泄漏节点或 Trigger 是否存在。

## 2. 请求与结果形状

请求是一个严格 JSON 对象，未知字段（包括 `raw`）、重复键外的多余字段、错误类型与未实现的 op 一律 `Rejected`。每次调用一个 op：

| op | 允许字段 | 成功 `data` |
|---|---|---|
| `node` | `node: uint>=1` | `{id,parent,edited_from,edited_into,trigger,ring,creator,clearance,created,lineage[]}` |
| `edits` | `node: uint>=1` | `{node,edits:[{id,node,source,target,kind,pos,part,ops,actor,authority,edit_grant,read_grant,write_grant,at}]}` |
| `who_can` | `node: uint>=1, verb?: read|edit|write, scope?: self|all` | `{node,verb,scope,grants:[{id,holder,verb,scope,node,fields,issuer,derived_from,at}]}` |
| `round` | `round: uint>=1` | `{round,events:[审计事件]}` |
| `failures` | `trigger?: string, since?: uint, limit?: 1..50` | `{failures:[审计事件]}` |
| `config_changes` | `trigger?: string, limit?: 1..50` | `{changes:[审计事件]}` |

成功信封：

```json
{"state":"Ok","op":"node","data":{...},"truncated":false,"audit":{"capacity":4096,"retained":123,"recorded":123,"dropped":0,"oldest_seq":1,"latest_seq":123}}
```

- `audit` 是查询时的索引计数；`dropped` 为环形溢出淘汰数，`retained` 从不超过 `capacity`。
- `truncated` 表示结果因行数、结构上限或 64 KiB 结果字节上限被裁剪；裁剪只丢尾部并保留稳定顺序，不会重组顺序或悄悄放大多条上限。
- 列表默认最多 20 条；`failures/config_changes` 可显式给 `limit<=50`，大于 50 或 0 是 `Rejected`（不静默钳制）。`round/edits/who_can` 固定上限 50 条；节点 lineage 与 edit ops 摘要各最多 64 项；整个工具结果序列化后最多 65536 字节。超限时 `truncated=true`。
- 审计事件项：`{seq,at_us,kind,trigger:{kernel,slot,generation,label}|null,round|null,data}`。`kind` 是事件名（如 `round.started`、`round.aborted`、`trigger.config_changed`、`macro.finished`）；列表按 `seq` 升序。
- 失败/拒绝状态：`{"state":"NotAuthorized","error":"not authorized"}`、`{"state":"Rejected","error":"trace: ..."}` 或 `{"state":"NotWired","error":"..."}`。NotAuthorized 文案对“不存在”和“无权读”完全相同；不返回节点/Trigger 存在性。

## 3. `node`、`edits`、`who_can` 的归档 ACL

这些 op 只读既有 Archive 元数据，与 `docs/CONTEXT-ACL.md` 的 `may_read` / `select_as` 边界一致：

- `node` 要求调用者（或可信宿主）对目标节点有**不限字段的完整 read**。`clearance` 不足、只有字段受限的 read 授权、无授权与不存在节点都返回同一个 NotAuthorized。元数据来自 checkpoints 列（parent/edited_from/edited_into/trigger_id/ring/creator/clearance/created）和结构化 lineage；不读取/不返回任何 item body、模型输出、裁剪后的 node 内容或密钥。`lineage` 是 root-first 结构链，最多 64 项并置 truncated。
- `edits` 也先要求目标节点完整可读，然后沿原有受限 `select_as` 语义查 `edit_index`（`node=? OR source=?`）；仅当新节点和来源节点都可完整读取时该行才可见，target 在不可读时置 null。即使调用者可读两端，返回的 `ops` 也只是结构摘要：`Keep/Delete` 给 op 与 count，`Edit` 给 op/count/replacement_bytes，**永不回显替换文本**。这样保留了元数据/血缘而不把敏感原文重新放射到模型上下文。
- `who_can` 首先要求节点完整可读。`scope=self`（默认）只返回调用者自己的 live grants：普通模型无论 Ring 都仅自身；archive 的撤销 tombstone/待完成撤销授权不会显示或参与决定。`scope=all` 只有在以下两种显式条件之一成立时可用：(a) 可信宿主 API `Host::trace_trusted`；(b) 非 Ring 2 的模型调用者除可读节点外，还在产生该节点的 Trigger 上持有 live 的**整目标 read manage/manage-manage 契约授权**（`@read` / `@@read`，`Harness::contract_manages_read`）。仅有 Ring 身份或普通 use read 不足以得到 all；否则返回与无权相同的 NotAuthorized，不给 data。`verb` 可过滤 read/edit/write；`scope` 字段输出实际生效范围。其他 holders/issuers 只来自 archive grants 记录，ids/issuer 安全化。
- ACL 的授权/撤销立即影响后续查询：不支持、被拒、无权、raw=true 与过大 limit 均在读到任何归档内容之前拒绝，无副作用。普通节点不可读而授权到同一分支后恢复可见属于既有 Archive 授权语义；此接口不新增旁路。

## 4. `round`、`failures`、`config_changes`：脱敏审计索引

Host 只把事件投影为以下结构，不存原始 `ObsEvent.data`：

- **允许的数值/布尔字段**：版本、计数、feed/frame id、root/parent round、invocation、`step_ticket`（宏运行器步骤票据）、effect id、准入等待数值、时间戳字段、direct/cascaded/renew/drained/uncertain、operator 的 authenticated 等固定结构字段；关键字段白名单见 `audit_index.rs`。`step` 单独处理：合法宏步骤 id（非空、最多 96 字节的 safe ASCII token）以字符串保留，旧记录中的布尔或整数值（历史数值型 step）也继续保留；含空白、非 ASCII、超长、浮点、null 或容器的原始值在投影时省略，读回 validator 对已存记录按同一规则 fail-closed。
- **允许的标识/枚举 token**：action/actor/branch/function/holder/id/kind/level/op/origin/program/source/status/target/to/verb/via/from（`step` 为上一项专用规则，不在此通用 token 列表内），以及 AnyMatching 的 `resolution`、可选的 operator 固定操作词 `operation/decision/result` 和专用闭集 `quarantine_reason(uncertain|success_without_device_success|no_device_report|unconfirmed)`（隔离原因不复用自由文本 `reason`；投影时即按该四值闭集归一，合法值精确保留，非法或非字符串值直接省略、不写入 `AuditRecord` 或 durable journal，读回 validator 另对伪造的已存记录 fail-closed）。`stream/frame_ids/child_rounds` 只接受数值数组。
- **配置变更**：只保留 `version, actor, paths[]`；`paths` 是从原 `changes[]` 投影出的字段路径（如 `input.blocks[0].text`），**不保存 before/after 值**。原始事件仍可带值供面板/调试，但 trace 永不返回。
- **错误/原因**：`reason`/`error` 的原始自由文本永不保留；经闭集关键词映射为固定类别（permission、revoked、withdrawn、timeout、cancelled、estop、admission、budget、quota、invalid、transport、provider、assembly、scene、refused、rejected、failed、error、other 等）。相同原因可能归为较粗类别，这是有意的隐私边界，不能用于精确诊断原文。
- **绝不允许**：模型输出/页面/SQL/工具参数原文、图片数据、完整 before/after 值、上下文 item、密钥或授权头。宏事件的 `value`、`steps` 明细、`usage` 对象不保存；只保留顶层 `invocation/id/version/kind/outcome/root_round/parent_round/origin/started_us/step/step_ticket/...` 等归因结构（顶层 `step` 按上述 safe ASCII token 或旧版标量规则保留，`step_ticket` 为数值）。`outcome` 只保留首标识符（`Failed(Timeout)` -> `Failed`，`Done(...)` -> `Done`）。
- **失败分类**：`round.aborted`、`effect.rejected`、`effect.uncertain`、`program.cancelled`、`admission.denied`、`estop`、`macro.refused`、`macro.finished`（outcome Failed/Cancelled/Aborted 或 uncertain=true）、`program.finished`（failed/cancelled/ConditionFailed）、`round.finished`（Failed/Cancelled/Aborted）、`intent.refused`、`tool.receipt_unsettled`、`tool.quarantined`（隔离即结果未确认）、`context.edit.refused`、`budget.refused`、`input.release_failed`、`operator.refused`（本地 operator 控制面的受审计拒绝；原始 bus 带固定完整 reason，durable 脱敏仍按 reason 闭集归类）等为 failure。其余事件只用于 round/config 查询。
- `round {id}` 返回：事件 `round==id`，或带 `data.root_round==id` 的宏派生事件；按索引顺序，最多 50 条后截断。`trigger` 为拥有者，宏子事件通过 root/parent round 归属到父轮来源。
- `failures {trigger?, since?, limit?}`：`since` 为“只返回 seq > since”（与 EventBus snapshot 一致）；可先取上次结果最后 seq 增量查询。默认 20，最大 50。无 trigger 过滤时只含调用者可审计 owner 的事件。`trigger` 为 Trigger 标签（如 T1/T1.2）；未知/不可读 filter 与无匹配相同空结果。
- `config_changes {trigger?, limit?}`：只含 `trigger.config_changed`；可按 Trigger 标签筛选，最大 50，默认 20。`paths` 只列目录字段路径。

## 5. 权限与可信宿主

- 模型只能审计：(a) 自己作为来源的事件（`event.trigger == round.source`，含以自己为 owner 的宏父子事件）；(b) 在其它目标 Trigger 上持有 live 的整目标契约 `read` use grant 的目标事件。无授权目标与不存在目标/轮次返回相同空集合或统一拒绝。Ring 身份本身不授读取权；Ring 2 即使伪造调用也被 handler 拒绝。
- `round/failures/config_changes` 依据事件的 Trigger owner + contract read。节点/编辑/授权依据 Archive ACL（见 §3）。两者不互相替代。
- `Host::trace_trusted(&self, request:&Value) -> Value` 是可信嵌入/宿主 API，不是模型工具：它绕过 Archive/Trigger ACL（宿主 root 语义），`who_can` 默认显示全部 live holders，返回同一 bounded 脱敏索引形状。Rust 侧调用者必须先完成自身认证；该 API 不能被模型工具参数触发。`Host::audit_stats() -> Option<AuditStats>` 返回容量/retained/recorded/dropped/oldest/latest；关闭时 None。
- 查询只读：`node/edits/who_can` 走 ArchiveHost 的只读连接/受限投影；`round/failures/config_changes` 只从内存索引快照读取。不调用 EventBus emit，不写节点/head/writer，不发模型请求或设备动作，不修改授权。调用方即使本次查询本身不 emit，正常模型轮仍按既有生命周期产生自己的事件/提交（查询不会额外产生）。`trace_trusted` 在静默态不改变 bus latest_seq、归档 head/version/pending、模型/设备计数或索引 recorded。

## 6. 配置、生成文档与测试

- `HostConfig.audit.query_enabled` / `audit.capacity` 是 HostConfig 字段，不是 Trigger 的 98 叶条件契约；`docs/CONTRACT.md` 契约字段不变（仍由生成器产生）。`docs/CONFIG.md` 字段表与 `FIELDS` 一致，含默认关闭/容量范围。
- `kernel/tests/provenance_query.rs` 使用正式 Host、真实 Scripted-like QueueTransport、真实归档 commit 中的 function_call_output 检验：默认关闭、Ring2 无 schema/伪造拒绝、Ring1/Functions 可选可见、compact/core-off 无快捷；node/edits/who_can(self)、权限/clearance/字段受限 read 拒绝与统一 NotAuthorized、manage-read 的 all 与可信宿主 API；round/failure/config 的真实事件与脱敏 canary（原始 bus/归档确实含 canary，trace 输出不含）；无 read/撤权后空结果或统一拒绝；raw/limit 超限拒绝；有界环形溢出与 dropped；查询前后 head/visible/pending/bus seq/模型请求/设备/audit recorded 不变。`audit_index.rs` 另有纯脱敏/宏归因/环形边界单元测试。
- 不删弱既有测试；P06 当前不承诺：跨重启持久审计/长期 SIEM、任意 SQL/正则/全文搜索、原始配置 before/after、观测事件全文、全文归因图/因果分析、P05 语义 content_classes 标签（本接口只预留读点；P05 合入后应沿用同一 may_read 与 index 白名单过滤）。

## 7. 已知未闭边界

1. 审计索引为进程内内存环：重启丢失（失败/诊断跨重启查询需后续 P08/持久审计线）；不替代 JSONL/面板和独立审计。
2. 容量溢出后旧事件无法找回，只有计数器；不提供时间范围游标，只有 `since` seq（failures）。
3. 原因/错误分类是闭集启发式，可能把不同原文归为同一类；可能有不可逆的信息损失，设计上优先不泄漏。
4. `config_changes` 路径可能与历史版本合并成具体数组下标；不保证语义字段树汇总。
5. `who_can` scope=all 的显式 manage 凭证定义在产生节点的 contract Trigger 上；若需要跨所有目标的全局审计角色，应由宿主通过 `trace_trusted` 封装或后续 ACL 设计，不能把 Ring 0 身份当凭证。
6. Archive 元数据查询不等待异步写入（无需 read-your-writes）；列出的总是该调用时已提交可见版本；查询不阻塞 writer。若 commit 尚 pending，最新节点可能还不可见，下一次可见后查询即可。
7. 节点级/字段级现有 ACL 不等于 P05 语义类别过滤；P05 合入时必须重访 node/edits/who_can/事件归属可见性，不在本包虚称覆盖。
