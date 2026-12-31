# Trigger 的执行组件和并发边界

一个 `TriggerConfig` 仍有一份配置版本、一次原子编辑和一条可追溯的生命周期。内核只在配置生效时更新执行组件。Host 负责顺序地交接每个 Turn、处理回执和提交效果。传输和程序可在各自的工作线程上推进。

## 从编辑到生效

| 输入 | 使用者 | 生效规则 |
| --- | --- | --- |
| 变更涉及的顶层分组 | [契约编辑](../kernel/src/contract/components.rs) | 只展开补丁命中的分组，保留未触及的有类型值。仍对完整候选配置执行校验、叶级授权、版本和重新准入检查。变更列表保留数组位置和可选对象语义。 |
| 调度与生命周期 | [DispatchPlan](../kernel/src/triggers/plan.rs) | 从已生效的不可变快照提取来源、优先级、抖动范围、上限、前缀依赖、过期与续约条件。Host 和 Kernel 使用同一组判断。在途数量、实际时间与权限始终现查。 |
| 广播地址 | [Subscriptions](../kernel/src/triggers/subscriptions.rs) | 按来源和名称找候选，包含通配符。用内核、槽位和代次核对 Handle，从当前生效版本读取匹配条件与优先级。按优先级降序、同级槽位升序派发。 |
| 执行目标、输入、推理和效果 | [执行输入](../kernel/src/triggers/plan.rs)、[提示词绑定](../kernel/src/prompt.rs) | 在使用处借用输入、采集、上下文、输出和有效性规则。没有提示词的程序跳过输入块构造。锁定的宏协议、实时程序版本、权限和场景检查继续生效。 |
| 资源请求 | [Admission](../kernel/src/admission.rs) | 从候选版本提取预算与语音来源条件，按实时独占绑定、突发额度及截止时间检查。 |

热改可以影响下一轮。需要排空的修改留在待生效版本，原订阅继续决定哪些投递需要处理。保留名称检查仍包含待生效版本。撤销待生效编辑会推进管理版本，保留原执行组件。旧轮次继续持有自己的配置与提示词快照。

纯定向信号不会成为广播候选。暂停和到期仍由投递路径产生原有回执。槽位失效后，旧 Handle 立即查不到实例。复用该槽之前清除旧候选，每槽至多保留一个。检查点只存原有数据，恢复成功后从已校验的配置重建派生状态。恢复失败时保留原内核及其订阅。

## 每次步进的工作

* CLI 的控制锁只保护停止请求与步进准入。紧急请求可在步内置位，下一道检查点处理。未交给执行者的批次尾项归还内核在途名额，已记的 RPM、触发次数和已发生的物理效果仍保留。已开始的轮次按实际结果结算。解析器已产出、还未交给执行者的指令逐条记 `intent.refused`。见[停止与回执](HOST.md#9-紧急停止)。
* 延迟准入按完整 Handle 查找。每个模型轮次用 RoundId 定位。只等传输且尚无数据的流可跳过解析和设备检查。空闲流及本次轮转未选中的流仍跟踪总线上的动作事件，推进游标不占用传输额度。发送、溢出及最后一个发送端释放都唤醒 Host。撤权、取消、子调用、动作回执、归档发布与待提交状态仍可推进。
* [事件总线](../kernel/src/obs/bus.rs)只为环中含动作事件的轮次保存末条序号。时间线读取在同一快照下推进游标，避免为每个模型复制其他轮次的事件载荷。动作事件被挤出时，仍查设备桥记录。
* 同一次[归档对账](../kernel/src/history/grant_batch.rs)达到四个不同持有人后，按每组最多 128 个持有人只查相关授权，使用同一 SQLite 读事务，并在查询前后合并撤权记录。跨连接写入使读集失效或发生读取错误时，整批回到逐持有人查询。对账结果只活在这次调用内。后续访问、撤权及效果提交仍走原有实时检查。

定时截止、过期、等待项和控制条件仍有线性检查。普通命名广播只取指定来源的同名与通配候选，事件本身以 `*` 广播时需要遍历该来源的名称。一次广播还要结算已有等待。大量同时到期或同时有消息时，所有符合条件的工作仍需处理。

## 三种独立的限额

1. 内核准入管理逻辑轮次、RPM、语音预留和单实例并发。同一前缀的依赖与冲突规则继续生效。
2. 可选的 `Host::set_model_batch_limit` 限制一次泵送处理的普通就绪传输流数量。积压时优先给上次服务较早的流机会。语音、撤权和回执结算不占这个名额。默认推进所有就绪流。详见[多轮公平](STREAM-DRAIN.md#55-多轮公平怎么保证)。
3. 可选的 `ModelCapacity` 限制同进程内共用模型或加速器的在途请求。每条路由可以要求多个额度池。共享同一个池的克隆才共享计数。HTTP 连接池仍独立限制连接。

嵌入式 Rust 调用方可将现有的三条 `ModelRoute` 传给下面的函数。两个视觉端点共享上限 4，第一个端点自身上限 2，独立语音端点不使用这两个池。

```rust
use hyperreactor_kernel::transport::{ModelCapacity, ModelRoute, ModelRouter};
use std::num::NonZeroUsize;

fn routes(vision_a: ModelRoute, vision_b: ModelRoute, voice: ModelRoute) -> ModelRouter {
    let gpu = ModelCapacity::new(NonZeroUsize::new(4).unwrap());
    let local = ModelCapacity::new(NonZeroUsize::new(2).unwrap());
    ModelRouter::with_capacities(vec![
        (vision_a, vec![local, gpu.clone()]),
        (vision_b, vec![gpu]),
        (voice, vec![]),
    ])
}
```

用 `Arc::new(routes(...))` 设置 `HostDeps::model`。多个 Host 可以共用该路由器，也可以在不同路由器中复用同一个池。若语音也用同一加速器，可以让全部路由共用总池，再给后台路由附加一个较小的共用池，为前台保留余量。调用 `active()` 和 `refused()` 分别查看在用数量和该池的累计拒绝次数。

Host 普通模型轮次在请求校验后、持久化派发记录前申请额度。配额不足会立即产生包含 `model capacity exhausted` 的 `round.aborted`，已经取得的其他名额一并归还。此时逻辑 Trigger 已触发，文本回执断开，未发送模型请求。调用方自行决定是否创建新的工作机会。直接使用 `ModelRouter::stream` 的调用方收到 `TransportEvent::Failed`。两条路径均无隐式等待、重试或换路由。

额度跟随发送端的所有权。在写入派发记录失败、派发前急停或最后一个传输发送端释放时归还。逻辑取消和收到完成事件都可能早于生产者退出。自定义传输必须在工作结束时才释放最后一个 `EventSink`，也要避免一直保留闲置克隆。这个上限计数本进程的生产者，无法证明远端服务已停止计算。跨进程共享硬件仍需在资源所有者处限流。

独立设备使用各自的 Host、设备桥和回执队列。共享同一物理输入、焦点或其他互斥资源时，应交给同一所有者串行提交。每个 Host 有独立的停止域。跨域取消由上层协调者发给各域。任务拆分、上下文取舍、分支冲突和结果综合留给 Harness。

## 验收与回退

* [急停与公平](../kernel/tests/trigger_stop.rs)覆盖定时、两种广播、直接派发、撤权、空流关闭和积压轮转。
* [模型容量与设备隔离](../kernel/tests/model_capacity.rs)包含 24 路竞争 3 个名额，以及两个 Host 各运行 64 条分支。一个设备回执延迟时，另一个设备按序完成两个程序动作。测试使用模拟传输和录制设备。
* [订阅对照](../kernel/src/triggers/subscriptions.rs)比较线性查找和索引查找。[补丁对照](../kernel/src/contract/delta.rs)比较整份文档和分组路径。[授权对照](../kernel/src/history/grant_batch.rs)覆盖并发撤权、损坏日志和跨批边界。
* 运行 `cargo test --offline --locked --manifest-path kernel/Cargo.toml --lib --test trigger_stop --test model_capacity --test contract_slots --test trigger_wiring --test host_llm -- --test-threads=1`。更广的验证见[测试说明](TESTING.md)。
* `Host::set_model_batch_limit(None)` 关闭分批上限，`ModelRouter::new` 保持原有容量策略。两项均不引入新的配置或检查点字段。使用旧版本回退时仍需留意其批中急停行为。
