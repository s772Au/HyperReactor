# Where to start · 从哪里读起

**[从一段视频到一个能改写自身工作方式的 Agent](DESIGN-COMPASS.md)** · **[What should an agent do while it waits for itself?](PHILOSOPHY.md)** · [项目治理](GOVERNANCE.md)

[开发方向与离线验收](checkpoints/2026-12-29-trigger-directions.md) · [Roadmap and shared scenario](../ROADMAP.md)

先看同一个方块的三种画面，再想想一个每秒观察十次、每次要等 300 毫秒才有答案的智能体应该怎么办。读完可以沿下面四个实验进入源码。它们分别验证设计中的一个条件，使用本地合成输入或脚本化模型。

Start with the moving square. Then try the four experiments below from the repository root. They use synthetic inputs or a scripted model. No provider key is needed. Most module references are in Chinese.

## Four experiments · 四个实验

```sh
cargo test --locked --manifest-path kernel/Cargo.toml --test dynamic_capture_edit combined_capture_edit_changes_the_next_request_and_invalidates_ready_blocks
cargo test --locked --manifest-path kernel/Cargo.toml --test freshness ten_hz_with_three_hundred_ms_latency
cargo test --locked --manifest-path kernel/Cargo.toml --test w3_stream w35_independent_resources
cargo test --locked --manifest-path kernel/Cargo.toml --test trigger_wiring rewind_after_returns
```

首次运行会先下载并编译锁定依赖。编译完成后，每条命令只选中一个测试，最后一行应包含 `test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;`（`filtered out` 的数量随该测试文件内用例总数变化）。

The first run downloads and builds the locked crates. After that, each command selects exactly one test and ends with a line containing `test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;` (the filtered-out count depends on how many tests that binary contains).

| Question · 问题 | What to look for · 读断言时看什么 |
| --- | --- |
| [Can an authorized manager change the next capture configuration?](../kernel/tests/dynamic_capture_edit.rs) | Capture window, format and budget edits reach the next request while in-flight rounds keep the old snapshot. 看下一次请求实际携带的新采集配置与在途轮次保留的旧快照。 |
| [Can an older turn still act?](../kernel/tests/freshness.rs) | Seven first-action samples over ten simulated ticks. 十次触发，前三个周期用于等待首批判断。 |
| [Can the agent speak while it clicks?](../kernel/tests/w3_stream.rs) | Speech completes while the click receipt is pending. 再看 `w35_explicit_after`，只改依赖为何会改变执行顺序？ |
| [What does a worker remember after a rewind?](../kernel/tests/trigger_wiring.rs) | Request lengths follow `1, 2, 1, 2, 1`. 观察五次请求的条目数，区别于供应商报告的缓存用量。 |

For the full first run, see the [five-branch example](../README.md#run-your-first-trigger) or [中文快速开始](../README.zh-CN.md#运行第一个-trigger). For a real click during an open stream, see the [browser check](../README.md#see-a-click-before-the-stream-ends) or [中文说明](../README.zh-CN.md#观察模型流结束前的真实点击).

## Module reference · 模块索引

| Question | Read | Inspect |
| --- | --- | --- |
| Why separate fast execution from slow planning? | [Philosophy](PHILOSOPHY.md) · [设计原则](DESIGN-COMPASS.md) · [Rings](RINGS.md) | [Ring autonomy tests](../kernel/tests/ring_autonomy.rs) |
| How does a trigger run? | [架构](ARCHITECTURE.md) · [内核](KERNEL.md) · [宿主](HOST.md) · [事件到回执](REQUEST-FLOW.md) | [Example](../kernel/examples/tg_demo.rs) |
| How do I configure it? | [配置](CONFIG.md) · [字段表](CONTRACT.md) · [运行指南](RUNBOOK.md) · [宏](MACROS.md) | [Registry](../kernel/src/contract/) |
| What goes to the model? | [模型轮](HOST-LLM.md) · [组装](REQUEST-ASSEMBLY.md) · [预算](BUDGET.md) | [Input tests](../kernel/tests/w5_input.rs) |
| When can the host act? | [流式处理](STREAM-DRAIN.md) · [协议](PROTOCOLS.md) · [传输](TRANSPORT.md) | [Stream tests](../kernel/tests/w3_stream.rs) |
| Which frame is current? | [时间线](TIMELINE.md) · [图像编码](ENCODINGS.md) · [变化检测](CHANGE.md) · [追踪](TRACKING.md) | [Video tests](../kernel/tests/verify_video.rs) |
| How does a device connect? | [设备协议](ADAPTER-PROTOCOL.md) · [坐标](COORDINATES.md) | [Chrome adapter](../browser/adapter.mjs) |
| What persists? | [归档](ARCHIVE-HOST.md) · [恢复指南](RECOVERY.md) · [访问控制](CONTEXT-ACL.md) · [来源](PROVENANCE.md) | [Recovery tests](../kernel/tests/host_recovery.rs) |
| What can I safely run? | [Operator safety](../SECURITY.md) · [策略](SECURITY.md) · [托管程序](MANAGED.md) | [Security tests](../kernel/tests/security.rs) |
| What has been verified? | [Baseline](BASELINE.md) · [Testing](TESTING.md) · [CI governance](ci/README.md) · [Test inventory](ci/TEST-INVENTORY.md) · [Roadmap](../ROADMAP.md) | [Contribution guide](../CONTRIBUTING.md) |

Older module notes include historical experiments, prior defaults and design comparisons. Use the checked-in tests and the generated field table for the selected revision. A historical benchmark cannot certify a new build.
