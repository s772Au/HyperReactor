# HyperReactor

[English](README.md) · [文档](docs/README.md) · [参与开发](CONTRIBUTING.md)

**一个用 Rust 实现的常驻 Agent Harness。** 它让程序和模型在同一套规则下并发观察、推理和行动。当前版本可独立运行。与外部智能体的协作仍在研究中，尚未集成。早期 Alpha，优先验证 Windows，Apache-2.0。

## 上一轮还没结束，下一轮能不能已经开始？

设想你正和一个智能体说话，它在帮你操作屏幕。你问它刚才为什么没点中。它开始解释。这时目标又出现了。

它得继续看。它可以边回答边动手。如果你说“停”，它还得听得进去。

这件事很难塞进一个顺序循环。观察要赶在目标消失前，解释要等证据，停止要能打断在途工作。**上一轮结束，只是下一轮可以开始的许多理由之一。**

HyperReactor 把“谁在什么条件下开始下一轮”交给 **Trigger**。定时器到了、画面发生变化、程序送来信号，都可以发起工作。Trigger 还决定这次看哪段时间、从哪段历史出发、调用哪个函数或模型、允许做什么，以及何时停下来。

每 100 毫秒看一次屏幕，模型要 300 毫秒才给出动作。若每来一帧就取消旧判断，模型再忙也点不到一次。若每个迟到的动作都照做，刚完成的操作又可能被覆盖。[动手跑四个实验](docs/README.md)。

## 谁来改进下一次反应？

第一次漏掉目标，模型也许需要回看它出现前的几帧。再遇到同类问题，可以提前采样，让一个本地函数追踪它，只在无法确定时请模型判断。负责观察的程序不必理解整项任务。负责改进流程的智能体可以花更长时间，比较几种做法，再修改后续的 Trigger。

从一次函数调用到一组长期协作的智能体，项目想保留同一种能力——**在任务运行期间，改变接下来怎样工作。** 这也是我们把 HyperReactor 视为 Harness 侧递归自我改进（RSI）基础设施的原因。今天可以实验的是并发调度、主动观察、流式动作、授权和上下文分支。怎样让系统在长期使用中持续改进，仍是开放问题。

## 运行第一个 Trigger

安装较新的稳定版 Rust，并准备可编译内置 SQLite 的 C/C++ 工具链。在仓库根目录执行以下命令。首次构建会下载锁定版本的依赖。示例无需模型密钥、Node.js 或浏览器。

```sh
cargo run --locked --manifest-path kernel/Cargo.toml --example tg_demo
```

这个[小程序](kernel/examples/tg_demo.rs)使用真实调度器和脚本化模型回复。父任务创建一个子任务，随后进入一次收尾检查。子任务每 100 毫秒到期一次，最多触发三次。即使每轮都请求续订，额度用完仍会停止。最后一行应为 `5 independent branches`。

试着把子任务的 `"ms":100` 改成 `"ms":500`。时间戳的间距会变化，提交的分支数仍为五个。

## 试试并行插话和程序回滚

两个示例都在真实 Rust 宿主上使用合成数据。锁定的依赖已缓存后，在仓库根目录离线运行。

```sh
cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example composable_harness
cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example evaluate_program_routes
```

- [并行插话](kernel/examples/composable_harness.rs)让脚本模型保持草稿输出流打开，由独立的 Trigger 回复两条消息。两次运行都以 `draft=committed` 结束。加装可选实时层后，`deliveries=[1, 0]` 表示卸载监听器后，第二次通知没有再启动监听轮。
- [程序选择](kernel/examples/evaluate_program_routes.rs)每次试用计分 16 次，另调用一次确认路由。第一个候选增加了误报，恢复原程序时 Trigger 配置版本前进到 3。第二个候选通过，配置版本前进到 4。可核对两行 JSON 中的 `keep` 和 `active.config`。

## 观察模型流结束前的真实点击

安装 Node.js 24、npm 和本机浏览器 Google Chrome（默认）或 Microsoft Edge。运行 `npm ci` 后，任选一条命令。

```sh
npm run test:ring2                            # Chrome
HRT_TEST_CHANNEL=msedge npm run test:ring2    # Edge
```

在 PowerShell 中使用 Edge 时，先设置 `$env:HRT_TEST_CHANNEL='msedge'`，再运行 `npm run test:ring2`。用 `$env:HRT_TEST_CHANNEL=$null` 恢复默认值。正常启动宿主时，在配置文件中设置 [`device.channel`](docs/CONFIG.md)。这两个浏览器都基于 Chromium。

查看输出中的 `BROWSER` 行。宿主摘要中的 `device.engine.channel` 记录请求的通道，`product` 和 `version` 由适配器从实际启动的浏览器读取。两种通道都沿用原有的 `CHROME` 计时标签。

测试以无头模式在所选浏览器中打开本地按钮页。本机模拟模型发出 `X` 后暂不结束响应。宿主解析已绑定的动作，测试核对模型请求中的蓝色像素，并确认点击已生效，才允许模型结束这一轮。这个实验验证先后顺序，不承诺特定延迟。

测试会替换[示例配置](browser/check-reaction.json)中的供应商地址。直接启动该配置会选择外部服务。针对本地页面和固定坐标的例外仅供此测试使用。接入真实环境前请阅读[安全说明](SECURITY.md)。

## 查看一次运行：JSONL、manifest 与本地面板

按 [CONFIG.md 第 6.1 节](docs/CONFIG.md) 保存 `scripts/model-script.json` 与 `local-demo.json`，不带 `--self-test` 启动；面板地址 `http://127.0.0.1:17391/`（以 `hr-host` 打印的 URL 为准）。运行中可查：

```sh
curl.exe http://127.0.0.1:17391/summary
curl.exe "http://127.0.0.1:17391/events?since=0"
```

启动初期第一次 `/summary` 可能为空，轮询 `/events?since=0` 直到出现事件。默认 `obs/events.jsonl` 跨多次运行追加，`events.jsonl.manifest.json` 只记录最近一次运行的元数据（不是事件计数）；下面的 Node 片段从最后一个 `host.started` 起只统计最近一次运行：

```sh
node -e "const fs=require('fs');const es=fs.readFileSync('obs/events.jsonl','utf8').trim().split(/\r?\n/).map(JSON.parse);const i=es.findLastIndex(e=>e.kind==='host.started');const r=es.slice(i);const n=k=>r.filter(e=>e.kind===k).length;console.log({run_id:r[0].data.run_id,committed:n('round.committed'),aborted:n('round.aborted'),applied:n('effect.applied')})"
```

**退出码 0 只表示正常停止，不代表每次发射都已提交**：请同时看 `round.aborted` 与 `round.committed`，不要只读 `applied`。字段说明见 [OBSERVABILITY.md](docs/OBSERVABILITY.md)，durable 检查点和可运行的嵌入恢复示例见 [RECOVERY.md](docs/RECOVERY.md)。

## 各部分如何配合

| 需要 | 机制 | 从这里读 |
| --- | --- | --- |
| 对定时器或变化的画面作出反应 | 事件路由、观察窗口、预编码帧 | [Trigger 契约](docs/CONTRACT.md) · [画面变化](docs/CHANGE.md) |
| 决定谁可以行动 | 授权、预算、撤销与版本化宏 | [三层分工](docs/RINGS.md) · [宏](docs/MACROS.md) |
| 让长任务可控 | 已提交历史、可编辑分支、上下文选择 | [归档](docs/ARCHIVE-HOST.md) · [访问控制](docs/CONTEXT-ACL.md) |
| 理解失败 | 宿主事件、本地面板与可复现测试 | [可观测性](docs/OBSERVABILITY.md) · [测试](docs/TESTING.md) |

英文与中文简介都覆盖了设计思路与第一次运行；更深入的工程参考大多为中文。[浏览文档](docs/README.md)。

## 继续了解

- [三层分工](docs/RINGS.md)区分目标工具集、当前兼容行为和实际授权。
- [文档索引](docs/README.md)从机制定位到源码、契约和测试。
- [参与开发](CONTRIBUTING.md)列出可以独立完成的任务、复现方法和评审标准。

## 帮助塑造下一个版本

特别有用的贡献，是能稳定复现“某个长任务拖慢短任务、历史越长响应越慢、采集晚于截止时间”的案例；[起步任务](CONTRIBUTING.md#starter-tasks)列出了调度、缓存行为、浏览器时序和文档方面的方向。请用本地合成数据复现，避免上传原始页面、请求或密钥，并同时提交失败样本与改进方案。

[Apache License 2.0](LICENSE) · [依赖声明](THIRD_PARTY.md)
