# 持久检查点与恢复指南

本文是运行恢复的公开操作指南，字段定义见 [CONFIG.md](CONFIG.md)（`archive.*`、`checkpoint.*`、`recovery.on_restart`），实现与严格边界见 [ARCHIVE-HOST.md](ARCHIVE-HOST.md)。恢复不是自动重放：重启后的 Trigger 默认暂停，不确定的设备效果只报告一次，不重新派发。

## 1. 配置：最小 durable 组合

`checkpoint.mode=durable` 需要显式 `checkpoint.path`、`checkpoint.fsync="FULL"` 与 durable `archive.path`（`archive.mode="durable"`），两者不能是同一文件。`recovery.on_restart` 只实现 `"pause"`；`"resume_rebased"` 会被配置校验拒绝。缺省 `checkpoint.mode="off"` 时不创建路径、不写文件，`Host::checkpoint_now()` 返回错误且没有 I/O。

下面是 durable 配置示例（静态字段形状真实可用；它不是“自动生成可恢复检查点”的一键脚本）。它复用 [CONFIG.md](CONFIG.md) §6.1 的周期脚本示例；`scripts/model-script.json` 与相对路径规则同该节，另把 `archive`/`checkpoint`/`recovery` 三节加为下文顶部的 durable 组合。

```json
{
  "kernel": {"slots": 16, "admission": {"base_rpm": 60, "hard_rpm": 90, "concurrency": 4}},
  "device": {"kind": "browser", "node": "node", "adapter": "browser/adapter.mjs", "url": "browser/adapter-fixture.html", "headless": true},
  "model": {"kind": "script", "path": "scripts/model-script.json"},
  "programs": {"trusted": ["kernel", "any_click", "track_click"]},
  "tools": {"enabled": true},
  "triggers": [{
    "ring": "reactor", "owner": "host", "anchor": "self",
    "rights": ["fire", "renew", "commit", "inference", "hid", "view"],
    "root_grants": [{"holder": "self", "target": "self", "right": "read"}, {"holder": "self", "target": "self", "right": "renew"}],
    "source": {"kind": "periodic", "period_ms": 1000},
    "schedule": {"priority": 1, "missed": "skip"},
    "limits": {"max_fires": 600, "budget": {"rpm_class": "reserved"}},
    "target": {"kind": "llm"},
    "inference": {"effort": "high", "protocol": "functions"},
    "input": {"blocks": [{"kind": "text", "text": "Look at the page and act on what you see."}], "tools": {"tail": ["click", "fill"]}},
    "capture": {"feeds": [{"id": 1, "formats": ["raw"], "window": {"latest": {"count": 1, "max_age_ms": 500}}}]},
    "output": {"actions": ["click", "fill"]},
    "lifecycle": {"renew_mode": "auto"}
  }],
  "panel": {"port": 17391},
  "obs": {"dir": "obs-recovery-demo", "rotate_bytes": 8388608},
  "archive": {"mode": "durable", "path": "recovery/archive.sqlite"},
  "checkpoint": {"mode": "durable", "path": "recovery/state.json", "fsync": "FULL"},
  "recovery": {"on_restart": "pause"},
  "security": {"policy": {"rules": {"url_scheme": "off", "scene_not_foreground": "off", "target_identity": "off", "hit_test_missing": "off", "unidentified_target": "off"}}}
}
```

首次运行该 JSON 若使用 `hr-host --config recovery-demo.json --self-test` 会按 §6.1 完成 8 轮/8 个 click；durable 模式在每步前写 write-ahead、步后用最新状态替换，并可通过嵌入宿主的 `Host::checkpoint_now()` 显式写下一个修订。产物是 `archive` 与 `checkpoint` 指定的 SQLite/JSON 文件（检查点含 revision、动态 Trigger/权限/宏元数据与 pending 描述符，不含密钥）。**注意（已实测的公开边界）：** `hr-host --self-test` 到时会优雅停止并收回/终止静态 Trigger；用这次自停止留下的检查点立刻以同一配置 `--recovery-check`，当前公开实现会 fail-closed 报 `the configured static Trigger differs from the recovered definition/Ring/Rights; refusing to silently replace recovered state`。因此本文不把 `--self-test` 自停止产物当作可恢复的 paused 快照，也不建议绕过该校验。可恢复检查点由嵌入 Host 在运行中调用 `Host::checkpoint_now()`（或正常驱动 step 的 write-ahead）后停止产生；公开可执行的 CLI 走查见 §2 的 `recovery_hrhost` 测试，它先用 Host API 创建运行中检查点，再用真实 `hr-host` 子进程验证恢复。

## 2. 重启后先查恢复报告（不会自动恢复工作）

公开仓库提供真实 `hr-host` 子进程恢复走查（不需要 Chrome 或模型密钥；测试内部用确定性记录设备，并用 Host API 先建立运行中的静态/动态 Trigger 与检查点）：

```powershell
cargo test --locked --offline --manifest-path kernel/Cargo.toml --release --all-features --test recovery_hrhost -- --nocapture --test-threads=1
```

该测试的 `run_probe` 真实执行 `hr-host --config <host.json> --recovery-check`（首次检查）与追加 `--recovery-resume` 的第二次检查；测试断言退出 0、`report.recovered=true`、报告的 revision 与写入一致、静态 T1/动态 T2 都恢复为 `paused`、未显式 flag 时 `resumed:0` 且 `before==after`、撤权根不回生，带 flag 时 `T2` 等恢复为 `running`。嵌入宿主时用同样的 `Host::checkpoint_now()` 创建检查点后，对同一配置运行：

```powershell
hr-host --config <你的durable配置.json> --recovery-check
hr-host --config <你的durable配置.json> --recovery-check --recovery-resume
```

`--recovery-check` 是单次恢复检查：使用确定性的进程内记录设备，不启动 Chrome/浏览器、不运行常驻调度循环，打印一行前缀为 `hr-host: recovery ` 的 JSON 后以 0 退出。JSON 含：

- `report`：`recovered:true`、`revision`、`saved_at_us`、`restart_policy:"pause"`、`restored_triggers`、`paused_triggers` 以及 `interrupted` / `abandoned` / `uncertain` 描述符列表。
- `before` / `after`：恢复检查前后逐 Trigger 的 label、status、fires 等状态；不加 `--recovery-resume` 时两者相同，恢复的 Trigger 为 `paused`，`resumed:0`。
- 检查辅助字段 `permission_checks` / `p05_checks`（撤权的根权限/凭据不回生）。

需要显式恢复时才加 `--recovery-resume`（仅与 `--recovery-check` 一起生效；见上方实际命令）。这会先打印恢复报告和 `before`，调用 `resume_all_recovered` 后打印 `after`；`resumed` 为实际恢复数量，`after` 中相应 Trigger 变为 `running`。不加 `--recovery-check` 的普通 `hr-host --config <durable配置.json>` 会恢复状态但保持恢复的 Trigger 暂停，不会擅自重放旧工作；常驻进程或嵌入宿主需要由宿主/调用方通过公开 API `Host::resume_recovered(handle)`（单个）或 `Host::resume_all_recovered()`（全部）显式恢复，并继续驱动 `step`/`deliver`。恢复 Harness 不会重新执行旧根授权；静态配置的 Trigger 定义/Ring/Rights 与检查点不一致时拒绝启动。

## 3. 报告里三类旧工作与不重放边界

- `abandoned`：旧 Program 轮次/调用未结束（例如程序请求描述符 `program_request` 或 `program:round:N`）；恢复只报告，不把它当作存活轮次继续。动态 Trigger 仍保留为暂停状态，旧轮次本身不恢复为运行中。
- `uncertain`：已派发但未收到终态的设备效果（`device_effect`）。旧效果保持不确定：**不自动重发、不补发、不取消已发生动作**；设备动作不可回滚（ARCHITECTURE I7）。若它是 Program 本地流且对应 Program 轮仍存活，恢复描述符的审计字段 `round` / `trigger` / `round_root` / `epoch` 保留该程序轮归因（owner 语义和 pending 设备策略不变；没有存活 Program 归因时这些字段为 null）；跨恢复的 round 编号是 Host-local，需连同 revision/Trigger handle 与崩溃前事件核对。详见 [OBSERVABILITY.md](OBSERVABILITY.md) 的恢复描述符 owner/attributed 段。
- `interrupted`：在途模型/模型请求等被中断的工作；同样报告一次，不把旧模型请求重放。`pending.dispatches` 中仍有 live 粒度的描述符会覆盖对应的粗粒度描述符；恢复报告不是设备收据。

**Receipts：** 设备终态在运行时由设备桥/观察事件报告；receipt 不持久化、不做跨崩溃 receipt linking，恢复后不会凭空补发旧回执。旧设备效果的迟到回执只在下一次真正由显式恢复后的新工作触发相应流程时才可能产生；恢复动作本身不重放旧动作，也不会把不确定旧效果伪造成 applied。

## 4. Fail-closed 与排查

- 空/截断/损坏 JSON、checksum 错、未知 schema、缺失或不匹配的 archive 证据会导致 `Host::try_new` 拒绝启动，不静默清空检查点。修复前先保留坏文件副本；不要用删除检查点掩盖启动错误。
- 同一检查点路径独占 owner；另一个进程已持有该 durable Host 时，重开失败而不是并行写。旧进程被硬杀后重启才回收 stale owner。
- 检查点只保存契约 Trigger/动态宿主状态与 pending 描述符；临时 turns/tokens、旧设备效果队列、权限墓碑/宏版本的生命周期仍按各自规则恢复（撤销的授权不会复活）。更多字段和严格范围见 [ARCHIVE-HOST.md](ARCHIVE-HOST.md) 与 `kernel/tests/host_recovery.rs`、`kernel/tests/recovery_process.rs`、`kernel/tests/recovery_hrhost.rs`。

## 5. 仓库自带可执行核对

```powershell
cargo test --locked --offline --manifest-path kernel/Cargo.toml --release --all-features --test host_recovery -- --test-threads=1
cargo test --locked --offline --manifest-path kernel/Cargo.toml --release --all-features --test recovery_hrhost -- --test-threads=1
cargo test --locked --offline --manifest-path kernel/Cargo.toml --release --all-features --test recovery_process -- --test-threads=1
```

它们验证 durable roundtrip、恢复后 paused、显式 resume、撤权/宏生命周期、真 `hr-host --recovery-check` 子进程、以及真实子进程硬杀后的去重/不重放。恢复指南本身不承诺重放旧效果来“补齐”副作用。
