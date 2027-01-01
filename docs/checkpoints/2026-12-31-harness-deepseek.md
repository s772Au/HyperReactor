# 2026-12-31 · Harness 设计方向与 DeepSeek 递进接入

## 目标

把 DeepSeek 接入 HyperReactor 的正式 Rust Harness 作为 Harness 设计工作的受控 Ring 1 角色，先协助整理证据，再逐步承担一个边界清楚的任务，最后在固定基线和独立验收下进行有限递归改进。

## 决定

- 复用 `hr-host` 已有的 `deepseek-official` Responses Provider，不新增第二个调度器或 Node 侧模型循环。
- 通过本地资源槽协作器只读选择已经探测为 `ready` 的 DeepSeek 订阅资源。当前可见资源是 `deepseek-go-1`、`deepseek-go-2` 和 `deepseek-pro`。桥接入口不会 claim、heartbeat、release、renew 或执行付费动作。
- 新增 `docs/examples/deepseek-harness-agent.json` 作为最小接入配置。它启动后一秒只发出一轮模型请求，输出有结构的文字候选，不直接执行设备动作、权限变化或源码。
- 用 A0–A4 能力等级和机器可读台账记录模型能做什么、证据是什么、何时可以提升。当前台账为 A4 MVP，候选提示仍未写回正式基线，A4 仅覆盖受限 append-only 任务文件。
- 任何候选都必须保留基线、失败样本、独立验收、回退条件和停止边界。模型不能修改自己的权限、成功标准或失败记录。

## 证据

- `kernel/src/transport/request.rs` 和 `kernel/src/host/config.rs` 已有 DeepSeek 官方 Responses 路径、密钥间接引用、模型轮次与工具转发策略。
- `kernel/tests/harness_deepseek.rs` 验证接入配置能通过正式 HostConfig 解析与语义校验，且不访问网络。
- `tools/validate-agent-capabilities.mjs` 验证能力等级、阻断记录、密钥间接引用和危险权限没有被示例配置打开。
- `tools/evaluate-harness-proposal.mjs` 已为 A1 提案建立独立验收入口，固定基线哈希、允许路径、保留权限、动作上限和必填字段。离线样例和真实模型提案均通过。
- `tools/run-deepseek-harness-agent.mjs --json` 已通过本地队列状态解析，选择器看到 `deepseek-pro` 为 `ready`，容量为 30，当前没有租约。密钥仍只从用户目录读取，不写入仓库、临时配置或证据摘要。
- 第一次真实自测被默认 Windows 临时目录 ACL 拦截，浏览器在模型请求前退出，模型请求数为 0。将 `TEMP`、`TMP` 和 `TMPDIR` 指向仓库内可写临时目录后重试成功，`deepseek-pro` 完成 1 轮，`model_requests=1`，设备动作和权限变化均为 0。证据保存在 `.orchestrator/evidence/deepseek-harness-1798748484434.json`。
- 早期真实请求通过资源槽桥接入口从用户目录注入密钥，未把 `HRT_DEEPSEEK_API_KEY` 写入当前会话、仓库或日志。那一轮只证明 A0 的受限协助链路，后续 A1 任务验收另有独立证据。
- A1 任务 `deepseek-harness-a1-compact-input` 已真实发出 1 个请求，宿主和资源选择均成功。正式 Host 的显式 `--capture-model-text` 已导出结构化提案，独立验收确认基线哈希、范围、保留权限和零动作约束，台账晋级到 A1。候选配置尚未自动写回正式基线。
- A2 已完成一次未参与调优的基线/候选对照。两次真实请求各产生 1 个模型请求，均零效果、退出码为 0。基线和候选提案均通过独立范围验收，必填字段完整，unsupported-claim 计数均为 0，候选提示少 72 字节。另有一次候选空文本回执，已作为质量风险保留，不能据此宣称候选已经普遍优于基线。
- A3 早期流程候选保留了七份失败证据。前四份来自旧 bridge 格式，没有 `capture_status` 字段但均没有可捕获提案，后三份显式记录 `capture_status=empty` 和 `output_types=[]`。提高任务级输出预算并修正提示后，结构化流程提案通过独立验收，A3 已按受限边界签收。
- GitHub PR #502 已合入主线，提供 Harness 侧离线多轮 RSI 合成协议。干净 `origin/main` 工作树验证 `evaluate_rsi_rounds` 为 20 个测试全通过，默认报告为 4 轮、1 次留出集采用、3 次拒绝、回滚确认、预算 68/88、独立最终审计改进为 true。该协议明确声明 `synthetic_fixture_only`，不调用模型或 Provider，只作为后续 DeepSeek A3/A4 接入的独立平台前置。

## 待证与提升条件

1. 在已记录的成功轮次之外，再用独立任务和未调优样本完成更多对照，记录请求数、响应回执、延迟和失败样本。
2. 让代理在不扩大权限的情况下独立完成更多设计任务，并由未参与生成的回放程序复核。
3. A4 硬化门槛已通过两个候选各五个周期的独立收据验收，仍需 Governance 裁决后才能考虑任何能力晋级。

## 回退

若真实供应端、输入脱敏、停止或独立验收任一项失败，停用 DeepSeek Trigger，保留 A0 配置和失败回执，不把失败候选写回正式运行时。若未来需要改变权限或允许宏编辑，先新建带日期的设计记录并复核三 Ring 影响。

