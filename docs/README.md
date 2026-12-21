# Documentation · 文档索引

Start with the [five-branch example](../README.md#run-your-first-trigger) or [中文快速开始](../README.zh-CN.md)。Most detailed implementation notes below are in Chinese. Historical design IDs are retained where the registry tracks field origins. The public repository includes neither original conversations nor internal audit logs.

| Question | Read | Inspect |
| --- | --- | --- |
| Why separate fast execution from slow planning? | [Philosophy](PHILOSOPHY.md) · [设计原则](DESIGN-COMPASS.md) · [Rings](RINGS.md) | [Ring autonomy tests](../kernel/tests/ring_autonomy.rs) |
| How does a trigger run? | [架构](ARCHITECTURE.md) · [内核](KERNEL.md) · [宿主](HOST.md) | [Example](../kernel/examples/tg_demo.rs) |
| How do I configure it? | [配置](CONFIG.md) · [字段表](CONTRACT.md) · [宏](MACROS.md) | [Registry](../kernel/src/contract/) |
| What goes to the model? | [模型轮](HOST-LLM.md) · [组装](REQUEST-ASSEMBLY.md) · [预算](BUDGET.md) | [Input tests](../kernel/tests/w5_input.rs) |
| When can the host act? | [流式处理](STREAM-DRAIN.md) · [协议](PROTOCOLS.md) · [传输](TRANSPORT.md) | [Stream tests](../kernel/tests/w3_stream.rs) |
| Which frame is current? | [主动视觉](ACTIVE-VISION.md) · [时间线](TIMELINE.md) · [图像编码](ENCODINGS.md) · [变化检测](CHANGE.md) · [追踪](TRACKING.md) | [Video tests](../kernel/tests/verify_video.rs) |
| How does a device connect? | [设备协议](ADAPTER-PROTOCOL.md) · [坐标](COORDINATES.md) | [Chrome adapter](../browser/adapter.mjs) |
| What persists? | [归档](ARCHIVE-HOST.md) · [访问控制](CONTEXT-ACL.md) · [来源](PROVENANCE.md) | [Recovery tests](../kernel/tests/host_recovery.rs) |
| What can I safely run? | [Operator safety](../SECURITY.md) · [策略](SECURITY.md) · [托管程序](MANAGED.md) | [Security tests](../kernel/tests/security.rs) |
| What has been verified? | [Baseline](BASELINE.md) · [Testing](TESTING.md) · [Roadmap](../ROADMAP.md) | [Contribution guide](../CONTRIBUTING.md) |

Older module notes include historical experiments, prior defaults and design comparisons. Use the checked-in tests and the generated field table for the selected revision. A historical benchmark cannot certify a new build.
