# 首次运行 Program 与 Macro（可复制 Runbook）

本文只给出可从公开仓库复制的入口、真实命令和应观察的结果；完整字段和语义仍以 [CONFIG.md](CONFIG.md)、[HOST.md](HOST.md)、[MACROS.md](MACROS.md) 为准。不要使用真实模型密钥；以下为本地脚本/内置程序路线。

## 1. 首次运行 Program（无模型、无密钥，真实宿主 + 无头 Chrome）

内置 Kernel Program 的 `capture` 不需要模型。先准备浏览器依赖（仓库已有锁定依赖）：

```powershell
npm ci
```

在仓库根保存 `program-demo.json`：

```json
{
  "device": {
    "url": "browser/adapter-fixture.html",
    "adapter": "browser/adapter.mjs",
    "user_data_dir": "profile-program-demo"
  },
  "obs": {"dir": "obs-program-demo"},
  "panel": {"port": 0},
  "security": {"policy": {"rules": {"url_scheme": "off", "scene_not_foreground": "off"}}},
  "triggers": [{
    "source": {"kind": "periodic", "first_ms": 1500, "period_ms": 2000},
    "limits": {"max_fires": 3},
    "target": {"kind": "program", "program": {"id": 18446744073709551615, "function": "capture"}},
    "rights": ["fire", "renew", "commit", "run", "view"],
    "capture": {"feeds": [{"id": 1, "formats": ["raw"], "window": {"preroll_ms": 300, "fps": 5}}]}
  }]
}
```

```powershell
cargo run --locked --manifest-path kernel/Cargo.toml --bin hr-host -- --config program-demo.json --self-test
```

**预期（本地 fixture 实测）：** 退出码 0；最后一行 JSON 摘要 `outcome:"stopped"`、`drained:true`、`triggers:1`、`rounds:3`、`rounds_committed:0`、`rounds_aborted:0`、`model_rounds:0`、`model.requests:0`、`effects.dispatched:3`、`effects.applied:3`（3 次 capture 各应用一次）。`obs-program-demo/events.jsonl` 含 `host.started`、`round.started`（`target:"program"`）、采集帧与 `round.finished`（或按限额结束的终态）。该纯 Program 配置的轮次发 `round.finished` 而不发 `round.committed`/`round.aborted`，因此新增的 `rounds_committed`/`rounds_aborted` 是字面 retained 事件计数 `0/0`，不是按 finished 反推提交数。这是 Kernel Program 自己跑完一轮；`18446744073709551615` 是内置 Kernel Program 的 id（`u64::MAX`），不是用户可安装版本号。对应公开进程测试：`kernel/tests/host_process.rs::a_pure_program_configuration_runs_and_stops_gracefully`（`cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test host_process a_pure_program_configuration_runs_and_stops_gracefully -- --test-threads=1`）。

**托管 Program（可选）：** 自己写 Rust/C++ 单文件 worker 需显式 `programs.managed.root` / `id_base` / `submissions`（`language:"rust"`、`trust:"trusted"`、`source` 指向审查过的源码），由宿主编译、握手并激活；目标 id 写 `id_base`（默认 `4294967296`）。`trust:"untrusted"` 永远拒绝，源码必须单文件且不可声明外部依赖。接口/拒绝见 [MANAGED.md](MANAGED.md)，可运行示例见 `kernel/tests/host_process.rs` 的 `a_managed_round_ends`、`a_pure_program_configuration_runs_and_stops_gracefully` 及 `kernel/examples/workers/threshold.rs`。

**Program 效果归属。** Program 的本地效果按 `round` 和 `effect_id` 归属。Program 与 Kernel Program 的终态 `effect_ledger` 只统计本轮直属效果。宏步骤另行核对。持久模式下，用 `action_id` 查询最近保存的设备结果，未知结果不重放。详见 [OBSERVABILITY.md](OBSERVABILITY.md)。

## 2. 首次运行 Macro（需要发布 + live use grant）

**能力边界先说清：** 宏注册表/授权是动态宿主状态；静态 `hr-host` JSON 不能声明或批准宏定义。发布必须由 Ring 0 批准者/Ring 1 模型 `define` 或嵌入宿主的公开 API 完成，并且调用者 Trigger 必须持有该版本 live `use` grant。只写一个 `target.kind:"macro"` 的配置而不发布、不授权，调度时会被明确拒绝（`macro.refused`，无 `macro.invoked`）。公开仓库没有“只靠 `hr-host` 配置文件发布宏”的入口；可用入口是模型 `define` 或 Rust 宿主 API。不要把 `target.macro.id` 当成已发布宏的证明。

可直接运行的公开参考实现是 `kernel/tests/direct_macro.rs`，它用正式 `HostConfig` 文本配置跑通 `target.kind="macro"`：

```powershell
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test direct_macro -- --test-threads=1
```

**完整可编译的首次运行示例：** `kernel/examples/macro_demo.rs` 把下面的步骤写成单一 `main`（真实公开 import：`host::config::{HostConfig, Resolved}`、`host::program::ProgramRegistry`、`macros::{MacroDef, Principal}`、`contract::perm::Level`；无模型密钥、无浏览器/网络）：

```powershell
cargo run --locked --offline --release --all-features --manifest-path kernel/Cargo.toml --example macro_demo
```

**实跑结果（Release all-features）：** 退出 0。它创建嵌入 `Host` 和 recording device，解析并 `publish_approved` 一个 click 宏 `id:"7" version:1`，以 `Principal::Trigger(T1)` 写 live `Level::Use` grant，`deliver` channel `r2` 后 `step`；输出事件计数 `effect.applied:1`、`round.started:1`、`macro.invoked:1`、`macro.step:2`、`macro.finished:1`（`kind:"returned"`, `direct:true`, `steps` 两项 Done）、`round.finished:1`、`round.aborted:0`；`device.acts` 恰一次 `Click {x:120,y:80}`，最后一行 `macro_demo: OK …`。这验证了发布→授权→直接调度→宏步骤设备回执→终态的完整公开 API 路径；它不是 `hr-host` 静态配置路线。

嵌入宿主时的最小步骤（与测试中的 `publish`/`direct_trigger` 及示例 `macro_demo.rs` 一致；`def` 是 `MacroDef` 或合法 legacy/rich `define` 形状）：

1. **创建宿主**：`Host::new(...)` 或 `Host::try_new(config, deps)`；令 `now` 为宿主时钟微秒。宏 id 用规范十进制字符串，例如 `"7"`；legacy `define` 生成的 `"T2.A"` 不能被数字直接目标寻址。
2. **发布并授权**：通过宿主宏运行器发布已批准定义（公开 API `host.macro_runner_mut().publish_approved(def, now)`；模型路径为 Ring 1 的 `define` 工具）。目标 Trigger 需要 live use grant。公开类型是 `hyperreactor_kernel::macros::Principal`（枚举变体 `Host`、`Trigger(Handle)`；`kernel/tests/direct_macro.rs` 用 `Principal::Trigger`），不要另造主体包装类型：

   ```rust
   use hyperreactor_kernel::{contract::perm::Level, macros::Principal};
   let principal = Principal::Trigger(target_handle);
   host.macro_runner_mut()
       .grant(None, principal, "7", 1, Level::Use, now)
       .expect("live use grant for direct macro target");
   ```

   也可由 `define` 的 `grant` 列表授予目标。高风险动作还需活的批准者批准（`Principal::Trigger(handle)` 为被批准者）；发布者当前权限必须覆盖定义声明的 `required_rights`。
3. **登记直接目标**：配置里的 Trigger 示例形状（字段名和权限要求见 [CONTRACT.md](CONTRACT.md) 与 [MACROS.md](MACROS.md) 第 12 节）：
   ```json
   {"slot": 2, "ring": "reactor", "owner": "T1", "rights": ["fire", "renew", "commit", "run"],
    "source": {"kind": "external", "external": {"channel": "go-macro"}},
    "limits": {"max_fires": 1},
    "target": {"kind": "macro", "macro": {"id": 7, "version": 1}},
    "lifecycle": {"renew_mode": "once"}}
   ```
   `target.macro.version:null` 选最高未退役版本；`1` 钉死版本；未发布/错版本/已退役/无 live grant 都拒绝。显式 `rights` 必须含 `run`；宏步骤实际权限（click 需 `hid`，program 需 `run+signal`，model 需 `inference` 等）还由调用者当前内核权限覆盖。
4. **调度并观测**：调用 `host.deliver(Event::ExternalChannel{channel:"go-macro".into()}, now+1)` 并用 `host.step(...)` 推进。成功事件链：`trigger.fired` → `round.started{target:"macro"}` → `macro.invoked{direct:true,...}` → 各 `macro.step`（及效果/子轮事件）→ `macro.finished{direct:true,kind:"returned",...}` → `round.finished`。启动前拒绝只有 `macro.refused` + `round.aborted`。也可在模型轮中发 `define`（旧式 `{"target":"T2","code":"A","steps":[{"click":{"x":10,"y":20}}]}` 或富式 `macro`/`bind`/`grant`）后用字符或 `macro` 工具调用；测试 `direct_macro.rs` 覆盖了发布、授权撤销、钉版本/退役、生命周期、设备失败/unknown 和并发竞态。

**Macro 边界：** 宏不能调用宏；直接目标不创建模型轮，也不自授权；参数固定为空对象（必填无默认参数会拒绝）。设备效果只一次终态，拒绝/不确定不会变成成功或重放；取消/超时后的迟到回执只更新 `device_end_us`/步骤实际 Done，不改写 outcome。宏的派生效果归因在 `round:null` + `invocation`/`step`/`stream`，不计入调用者直属 `effect_ledger`；`macro.finished` 的 `drained` 只等已接受设备效果，不等待未回复的 program/signal 子轮。`last_macro_result` 在并发下只对应最后完成/被拒绝的一次，不是合并视图。详见 [MACROS.md](MACROS.md) 第 12 节与 [OBSERVABILITY.md](OBSERVABILITY.md)。

## 3. 常见拒绝与定位

| 现象 | 原因/修正 |
|---|---|
| `macro.refused` + `round.aborted` | 宏未发布、版本错/已退役、无 live `use` grant、批准撤销、缺必填参数或目标 id 非规范十进制；先检查发布/授权（§2 步骤2）与 `macro.refused.reason`。 |
| Program 目标配置报 `not installed by this host` / `no entry` | 目标 id 必须为 `18446744073709551615`（Kernel）、已启用工具程序 id，或 `programs.managed.id_base`；函数名必须是该程序入口。 |
| Program 部署拒绝 `untrusted sources are never deployed` / 依赖/语言错误 | 仅部署审查过的可信单文件 Rust/C++；检查 `programs.managed.submissions[0]`。 |
| `round.aborted reason:"deadline"` 或 in-flight 被隔离 | 托管轮次的宿主侧期限取 `programs.call_timeout_ms`（`0` 保留缺省 30 秒；正数时以该值为期限，到点由宿主取消并报 `round.aborted reason:"deadline"`）。部署器看门狗在 `0` 时保留默认 5 秒，正数时取该值加 1 秒作为兜底；默认 5 秒看门狗会先隔离无回复调用（`CallIsolated{reason:"TimedOut"}`）。部署器看门狗兜底与宿主取消不是同一层时限，排查时需分别检查 worker 回复与阻塞。 |
| Kernel Program 回报 `rejected=1` 且 `dispatched=0` | 检查派发前的最终守卫和 `effect.rejected` 事件。到达设备桥前的否决不会产生设备票据。 |

真实浏览器 P03 Estop 物理释放语义见 [OBSERVABILITY.md](OBSERVABILITY.md) 第 8 节；多轮 JSONL 与 manifest 见该文第 6 节。

## 4. AnyMatching 隔离处置（W5-3，显式本机 operator 控制面）

默认关闭：普通 `hr-host --config ...` 不创建任何 operator 监听、路由或 capability。只在确实需要人工确认/解除隔离时，显式配置全部三个选项（actor 须为有界 ASCII token；token 文件只存高熵秘密，不要放进 argv/日志/仓库）：

```powershell
hr-host --config <host.json> --operator-port 17392 --operator-token-file C:\private\operator.token --operator-actor local-admin
```

预期 stdout 有 `hr-host: operator http://127.0.0.1:17392/operator/v1`（不含 token），最后摘要含 `operator` 端点。只在本机用 native 客户端向该端点发送明文 HTTP（**仅回环，不是 HTTPS**） `POST /operator/v1`：`Authorization: Bearer <文件内容>`、`X-HRT-Operator: 1`、`Host: 127.0.0.1:17392`，且**不要发送 `Origin`**。请求体仅封闭 JSON，如 `{"op":"list"}`、`{"op":"stats","task_scope":0,"task_id":<hash>}`、`{"op":"confirm",...}`、`{"op":"release",...}`、`{"op":"resolve","task_scope":0,"task_id":<hash>,"member_namespace":1,"member_object":1,"member_generation":1,"resolution":"released"}`。不要用浏览器/面板代发，也不要把它当 `/estop`。

典型处置：看到 `tool.quarantined`（记录 `task_scope/task_id/member_* / quarantine_reason/since_us`）→ `stats`/`list` 核对 → 有隔离时 `confirm` 会得 `409 Quarantined`，须先 `resolve` 具体 member；`resolve Released` 只解除隔离，**下一次显式 any 调用**才可能重选；`resolve Consumed` 记为已发生并继续去重；`release` 若仍有在途得 `409 InFlight`，无在途成功才发 `tool.task_released`，绝不重放。成功另有 `operator.access`，拒绝有 `operator.refused`（既有 bus/AuditIndex）；`operator.refused` 在 durable 审计归 failure。完整协议/安全边界/验证命令见 [OPERATOR-CONTROL.md](OPERATOR-CONTROL.md)。
