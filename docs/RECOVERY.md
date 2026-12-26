# 持久检查点与恢复指南

本文是运行恢复的公开操作指南，字段定义见 [CONFIG.md](CONFIG.md)（`archive.*`、`checkpoint.*`、`recovery.on_restart`），实现与严格边界见 [ARCHIVE-HOST.md](ARCHIVE-HOST.md)。恢复不是自动重放：重启后的 Trigger 默认暂停，不确定的设备效果只报告一次，不重新派发。

显式续订的 Trigger 在静默结束后可能还欠一轮 Grace。新检查点用可选字段 `pending_grace` 保存尚未启动的确认轮。重启后依旧先暂停，明确恢复时只允许这一次确认，普通事件不能抢在它前面。已启动但尚未结束的确认轮按中断处理，恢复时停止该来源，避免再次派发。已停止的实例也不会因重启重新获得发射资格。

旧检查点没有该字段，无法从旧数据推断当时是否欠一轮确认。旧版读取器会拒绝含新字段的检查点，回退前请保留与目标版本兼容的备份。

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
    "schedule": {"priority": 1, "max_inflight": 1, "missed": "skip"},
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

**`--self-test` 的实测预期（不是固定的 8 轮承诺）：** durable 模式在每步前写 write-ahead、步后用最新状态替换，并可通过嵌入宿主的 `Host::checkpoint_now()` 显式写下一个修订。周期 Trigger 的上下文需要按顺序提交时示例显式写了 `schedule.max_inflight:1`：一次本地验证在 durable 配置上观察到加该字段后的自测为 **4 次发射、4 次 committed/finished、4 个 applied、0 个 aborted**；另一次本地复跑更新后的同一示例得到 **8 次发射、8 次 committed/finished、8 个 applied、0 个 aborted**。串行化在这两次实测中都避免了下文的重叠 stale-abort，但在同样 8 秒窗口里写盘/启动/调度耗时决定实际发射数，**4–8 轮都可能，绝不能把 4 或 8 当作硬保证**。

**没有 `max_inflight:1` 的时序风险（已复现与保留的反例）：** 默认周期模型轮允许重叠（`max_inflight` 默认 4），durable 提交若在旧 archive head 上迟到会 fail-closed：一次本地验证观察到 **7 次发射、7 次请求、7 次 applied/dispatched，但只有 4 个 `round.committed`/`round.finished`，另有 3 个 `round.aborted`，原因 `archive commit conflict: stale archive commit: follow=true base point is not the exact current archive head`**；三次点击均已 applied，说明 aborted 不等于无副作用。该冲突是时序敏感的：后续本地复跑同文档配置曾得到 7 次发射且 7 次 committed、0 aborted，另一次得到 8 次发射且 8 次 committed、0 aborted。因此：**不要宣称 durable self-test 确定 8 轮或 0 aborted；必须检查 JSONL 实际 `round.committed`/`round.finished`/`round.aborted` 计数**。

**摘要中的轮次结果（additive retained 观测）：** 宿主最后一行 JSON 摘要现在同时给出 `rounds`、`rounds_committed`、`rounds_aborted`，以及 `model.requests`、`effects.applied/dispatched/denied/rejected/uncertain` 等既有字段。前三个计数来自**同一份 retained 总线快照**：分别计数仍被有界环保留的 `round.started`、`round.committed`、`round.aborted`；`0` 合法，且不改变退出码或既有键。它们不是 durable 总数：`events.dropped` 是环满时淘汰的事件数，若 `events.dropped > 0`，这些保留计数可能低估实际轮次（尤其已终结的早期轮）；跨运行或需要完整历史时仍按 `host.started.run_id` 分组检查 JSONL（见根 README 的命令）。因此 `exit_code:0` + `applied:7` 仍不能说明 7 轮都提交成功；看 `rounds_committed`/`rounds_aborted` 的保留值，并在 `events.dropped > 0` 或需要 durable 审计时以 JSONL 的 `round.committed`/`round.aborted` 为准。

**产物与纯 CLI 恢复边界：** 产物是 `archive` 与 `checkpoint` 指定的 SQLite/JSON 文件（检查点含 revision、动态 Trigger/权限/宏元数据、pending 描述符，以及持久模式有界的设备证据/回执历史——最多保留最近 256 条并含当前未完成票据，按事件 `action_id` 通过 `Host::device_receipts()` 查询；空历史不写新字段、旧 v1 可读；详见 [OBSERVABILITY.md](OBSERVABILITY.md) 的“按动作读取回执”；不含密钥）。`hr-host --self-test` 到时会优雅停止并收回/终止静态 Trigger；它不产生可恢复的 paused 快照。为让此事实随产物可验证，自测结束会在 checkpoint 旁留下 `<checkpoint文件名>.self-test.json` 显式标记（绑定该 checkpoint 原始字节 SHA256 与 revision）；最后一行摘要含 `self_test` 对象：`resumable:false`、`reason`、`checkpoint`、`non_resumable_marker` 与 `guidance`。`--recovery-check`/`--recovery-resume` 对这个未被后续真实保存替代的标记 fail-closed 退出 2，stderr 引导使用 `Host::checkpoint_now()`（见 §2.1）而不是把自测产物当恢复点；旧版自测产物仍由静态 Trigger 定义比对 fail-closed 拒绝，不放宽定义校验。后续嵌入宿主用 `Host::checkpoint_now()` 成功写下 revision 更高的有效快照时，旧标记因字节/版本不匹配自然失效，无需改写有效 checkpoint。可恢复检查点必须由嵌入 Host 在运行中调用 `Host::checkpoint_now()`（或正常驱动 step 的 write-ahead）后停止产生；无需也不应把 `--self-test` 当恢复验证。

## 2. 重启后先查恢复报告（不会自动恢复工作）

### 2.1 完整可运行示例：嵌入 Host 写检查点 → 真实 CLI check/resume（实跑 happy path）

`kernel/examples/recovery_demo.rs` 是不需要 Chrome、Node 或模型密钥的完整程序：它用公开 API `HostConfig::check`、`HostDeps`、`Host::try_new`、`register_planned`、`allow_root` 建立运行中的静态 Trigger，调用 `Host::checkpoint_now()` 得到 revision 1 的检查点后 `drop(host)`，并写出可供真实 `hr-host` 读取的 `host.json`。在仓库根选择一个新的状态目录（示例拒绝覆盖已有 `host.json`）：

```powershell
cargo run --locked --offline --release --all-features --manifest-path kernel/Cargo.toml --example recovery_demo -- target/recovery-demo
cargo run --locked --offline --release --all-features --manifest-path kernel/Cargo.toml --bin hr-host -- --config target/recovery-demo/host.json --recovery-check
cargo run --locked --offline --release --all-features --manifest-path kernel/Cargo.toml --bin hr-host -- --config target/recovery-demo/host.json --recovery-check --recovery-resume
```

**实测结果（Release all-features，round117 只读检查后）：** 第 1 条退出 0，打印 `wrote … revision 1; T1 status at save: Running`，不启动浏览器/模型。第 2 条真实 `hr-host --recovery-check` 退出 0，输出 `hr-host: recovery {…}` 且含 `read_only:true`：`report.recovered=true`、`restart_policy:"pause"`、`restored_triggers`/`paused_triggers` 各含 T1 slot0 generation1、`restored_permissions:3`、`interrupted/abandoned/uncertain:[]`；`before` 与 `after` 都是 `{label:"T1",status:"paused"}`，`resumed:0`；检查前后状态目录内 checkpoint/archive 等所有文件字节不变、无新增锁/tmp/JSONL。第 3 条显式 `--recovery-check --recovery-resume` 退出 0：`before` 为 paused、`after` 为 `{label:"T1",status:"running"}`，`resumed:1`，并含 `permission_checks`/`p05_checks`；退出后 checkpoint revision 增大（这是唯一显式写入/恢复操作）。

**只读契约（round117 修正）：** 不带 `--recovery-resume` 的 `--recovery-check` 在任何 JSONL/manifest/panel/bus/Host/checkpoint store/archive writer 创建之前分支到纯检查：读取并校验 checkpoint bytes/checksum/schema；校验配置的 `recovery.on_restart`、静态 Trigger 定义/Ring/Rights 与恢复记录一致、P05 凭据成对一致；用只读 SELECT（archive 以 SQLite `mode=ro&immutable=1` URI 打开，不建 `-wal/-shm`、不加锁）读取 archive durable max 与已保存 head 节点存在性，并校验 `ArchiveRef.item_labels`：与显式恢复 `check_archive` 共享同一 `item_label_evidence_from_db` 计算（saved revision/item_rows/labeled_nodes/audit maxima/SHA-256 digest 对当前 DB metadata）；saved revision 高于当前 DB（旧 archive 回滚）拒绝，同 revision 任一字段/digest 不一致（含缺失/篡改 item rows/audit/标记）拒绝，严格更新的合法 post-checkpoint metadata 接受，旧 checkpoint 的 `item_labels=None` 字段保持兼容；校验失败与 resume 同样在打开 Host 前 fail-closed。用纯内存 `restore_kernel` 计算恢复状态与 paused 列表并报告 `uncertain/interrupted/abandoned`。它不获取 `checkpoint.lock`、不创建目录/锁/临时文件、不运行 migrations、不启动设备/模型/浏览器、不调用 `Host::step`、不写 checkpoint/archive，也不写 JSONL 或 manifest。正常退出码 0 且 JSON 带 `read_only:true`；健康检查前后状态目录所有文件字节/哈希一致且重复检查幂等。checkpoint 缺失时退出 0、`report:null`、`before/after:[]`，不创建任何文件；损坏/checksum 错/static 不匹配/archive 不一致 fail-closed 退出 2、stdout 为空、文件不变。此只读 archive 查询只读取静止的主 archive 文件；若活 writer 或未 checkpoint 的 WAL 仍有未落主文件数据，可能因证据陈旧而 fail-closed 拒绝，不会为了检查去改写 archive。只有显式 `--recovery-check --recovery-resume` 会建立可写 Host、驱动必要的启动检查并恢复 paused Trigger；它推进 checkpoint revision，仍不重放旧 pending/设备效果、不改变旧效果的 uncertain 事实。普通不带 `--recovery-check` 的 durable 运行仍按原有恢复规则（默认 pause，显式 API 才 resume）。

### 2.2 仓库自带真实子进程恢复测试

公开仓库提供真实 `hr-host` 子进程恢复走查（不需要 Chrome 或模型密钥；测试内部用确定性记录设备，并用 Host API 先建立运行中的静态/动态 Trigger 与检查点）：

```powershell
cargo test --locked --offline --manifest-path kernel/Cargo.toml --release --all-features --test recovery_hrhost -- --nocapture --test-threads=1
```

该测试的 `run_probe` 真实执行 `hr-host --config <host.json> --recovery-check`（只读首次检查，断言完整状态目录 snapshot 前后逐字节相同、无 lock/tmp/JSONL 新文件、`read_only:true`）与追加 `--recovery-resume` 的唯一显式写入检查；断言退出 0、`report.recovered=true`、报告的 revision 与写入一致、静态 T1/动态 T2 都检查/恢复为 `paused`、未显式 flag 时 `resumed:0` 且 `before==after`、撤权根不回生，带 flag 时 `T1/T2` 恢复为 `running`、revised revision 增长，且 `permission_checks`/`p05_checks` 中撤权根保持撤回、P05 仍一致。`recovery_operator_contract` 另外真实子进程验证 corrupt/checksum、`resume_rebased` 配置拒绝、static 定义不一致均在 stdout 空/退出 2 下保持字节不变，验证 uncertain `step_write_ahead` 描述符只在只读报告出现一次且不重放/不写盘，并验证 self-test 标记拒绝会引导 `Host::checkpoint_now()`、真实 checkpoint_now 后旧标记失效。嵌入宿主时用同样的 `Host::checkpoint_now()` 创建检查点后，对同一配置运行：

```powershell
hr-host --config <你的durable配置.json> --recovery-check
hr-host --config <你的durable配置.json> --recovery-check --recovery-resume
hr-host --config <你的durable配置.json> --recovery-check --recovery-receipts
```

`--recovery-check` 是单次只读检查：默认（无 `--recovery-resume`）不启动 Host/设备/浏览器/调度循环、不写 JSONL/manifest/panel、不拿 checkpoint 锁或写 durable 文件；打印一行前缀为 `hr-host: recovery ` 的 JSON 后以 0 退出。JSON 含：
- `read_only:true`、`report`（`recovered:true`、`revision`、`saved_at_us`、`restart_policy:"pause"`、`restored_triggers`、`paused_triggers`、`interrupted`/`abandoned`/`uncertain` 描述符列表）、`before`/`after`（逐 Trigger 的 label、slot、generation、status；只读检查中两者相同且 live 恢复实例为 `paused`）、`resumed:0`。
- 纯检查不输出 `permission_checks`/`p05_checks`，因为它没有执行 Host/Archive 运行时；它仍校验静态定义以及 P05 快照成对一致与 archive 只读证据。显式恢复输出才含这两个字段，用于核对撤权根不复活和 P05 凭据一致。
**可选只读持久设备收据投影。** 仅当纯只读检查同时给 `--recovery-check --recovery-receipts`（且不给 `--recovery-resume`）才增加顶层 `persisted_device_receipts`；无此新 flag 的旧 `--recovery-check` 输出字节保持不变，不新增字段。该对象是 `{total, returned, omitted, records}`：`total` 是解码后的 `checkpoint.pending.device_records` 原始条数，`records` 是其中**按持久化存储顺序的最后至多 512 条**（固定显示尾部；不是按 `at_us` 排序，也不是“最近/chronological latest”声称），`returned=records.length`，`omitted=total-returned`。空/缺失列表或无既有 checkpoint 时为 `total:0, returned:0, omitted:0, records:[]`；合法 checkpoint 的 256 条已结算历史加未完成 `pending`/`possible` 可超过 256，仍按实际 raw 条数正常返回，512 只是显示上限而非持久化/有效性界限；超出时以 `total/omitted` 明示省略，不静默丢弃。
- `persisted_device_receipts` 是**持久化的原始审计证据投影**，不是恢复后的 `Host::device_receipts()`：`pending` 保持 raw `pending`，不转成 `uncertain`、不限制为运行时256条历史、不声称已作身份/会话/唯一性/票据-结果验证（目前仅沿用 checkpoint 解码/serde 形状校验；纯检查不调用 `recover_receipts`，不验证其语义、不授权、不重放）。每条仅输出已脱敏的 typed `DeviceRecord` 字段（`id`、`trigger`、`round`、`effect_id`、`invocation`、`ticket`、`outcome`、`at_us`）：无动作参数、错误原文、帧、路径、原始载荷或可执行句柄；这些数字身份只是关联标签，不能操作设备。该可选投影仍完全只读：不 boot Host、不取锁、不写检查点/JSONL、不写 archive，快照字节与 mtime 不变；损坏仍按既有校验 fail-closed、stdout 为空。`--recovery-receipts` 只允许与纯 `--recovery-check` 同用，和 `--recovery-resume`、其他模式或无 `--recovery-check` 的组合在读取配置前以 typed `invalid_argument`、退出码 2、stdout 空拒绝。
- 非零退出：配置（含 `resume_rebased` 未实现拒绝）、checkpoint 损坏/校验和不匹配、静态定义不一致、archive 证据不一致或 self-test 标记拒绝均退出 2、stdout 为空、stderr 有带原因的 `hr-host: recovery-check:` / `hr-host: recovery refused:`，且不写任何文件。

需要显式恢复时才加 `--recovery-resume`（仅与 `--recovery-check` 一起生效；见上方实际命令）。这会先打印恢复报告和 `before`，调用 `resume_all_recovered` 后打印 `after`；`resumed` 为实际恢复数量，`after` 中相应 Trigger 变为 `running`。不加 `--recovery-check` 的普通 `hr-host --config <durable配置.json>` 会恢复状态但保持恢复的 Trigger 暂停，不会擅自重放旧工作；常驻进程或嵌入宿主需要由宿主/调用方通过公开 API `Host::resume_recovered(handle)`（单个）或 `Host::resume_all_recovered()`（全部）显式恢复，并继续驱动 `step`/`deliver`。恢复 Harness 不会重新执行旧根授权；静态配置的 Trigger 定义/Ring/Rights 与检查点不一致时拒绝启动。

## 3. 报告里三类旧工作与不重放边界

- `abandoned`：旧 Program 轮次/调用未结束（例如程序请求描述符 `program_request` 或 `program:round:N`）；恢复只报告，不把它当作存活轮次继续。动态 Trigger 仍保留为暂停状态，旧轮次本身不恢复为运行中。
- `uncertain` 包括派发前的保守记录（`device_request`）和等待设备回执的动作（`device_effect`）。候选可能因资源冲突、依赖或守卫未通过而未发出。重启不重放动作，已经发生的物理效果不能回滚。轮次归属与设备所有权分别记录，详见 [OBSERVABILITY.md](OBSERVABILITY.md)。
- `interrupted`：在途模型/模型请求等被中断的工作；同样报告一次，不把旧模型请求重放。`pending.dispatches` 中仍有 live 粒度的描述符会覆盖对应的粗粒度描述符；恢复报告不是设备收据。

**跨重启核对动作。** 持久模式下，按派发或终态事件的 `action_id` 在 `Host::device_receipts()` 中查找。最近 256 条历史和当前未完成的票据随检查点保存。崩溃时以最后一次成功保存为准。已返回票据但无终态的动作恢复为 `uncertain`，只有派发前证据的候选保留为 `possible`。两者均不可重放。历史记录没有设备操作权。字段、保留范围与降级限制见 [OBSERVABILITY.md](OBSERVABILITY.md)。

## 4. Fail-closed 与排查

- 空/截断/损坏 JSON、checksum 错、未知 schema、缺失或不匹配的 archive 证据会导致 `Host::try_new` 拒绝启动，不静默清空检查点。修复前先保留坏文件副本；不要用删除检查点掩盖启动错误。
- 同一检查点路径独占 owner；另一个进程已持有该 durable Host 时，重开失败而不是并行写。旧进程被硬杀后重启才回收 stale owner。
- 检查点保存契约 Trigger、动态宿主状态、pending 描述符和有界的设备回执历史；临时 turns/tokens、旧设备效果队列、权限墓碑/宏版本的生命周期仍按各自规则恢复（撤销的授权不会复活）。更多字段和严格范围见 [ARCHIVE-HOST.md](ARCHIVE-HOST.md) 与 `kernel/tests/host_recovery.rs`、`kernel/tests/recovery_process.rs`、`kernel/tests/recovery_hrhost.rs`。

## 5. 仓库自带可执行核对

```powershell
cargo test --locked --offline --manifest-path kernel/Cargo.toml --release --all-features --test host_recovery -- --test-threads=1
cargo test --locked --offline --manifest-path kernel/Cargo.toml --release --all-features --test recovery_hrhost -- --test-threads=1
cargo test --locked --offline --manifest-path kernel/Cargo.toml --release --all-features --test recovery_operator_contract -- --test-threads=1
cargo test --locked --offline --manifest-path kernel/Cargo.toml --release --all-features --test recovery_process -- --test-threads=1
```

它们验证 durable roundtrip、恢复后 paused、显式 resume、撤权/宏生命周期、真 `hr-host --recovery-check` 只读字节不变子进程、self-test 不可续标记/引导、`resume_rebased` 拒绝、以及真实子进程硬杀后的去重/不重放。恢复指南本身不承诺重放旧效果来“补齐”副作用。
