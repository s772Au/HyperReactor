# DeepSeek 资源槽接入

HyperReactor 使用 `TransferKit-local/resource-queue` 作为 DeepSeek 订阅资源的状态来源。资源队列只负责协调和观测，不能启动、续租或购买供应端资源。

## 运行方式

先查看可用资源，不会发起模型请求，也不会写入租约。

```powershell
npm run agent:deepseek -- --json
```

需要执行一次受限 Harness 自测时，显式加上 `--run`。

```powershell
npm run agent:deepseek -- --run --json
```

入口会读取队列的 `status` 输出，选择容量最大的 `ready` DeepSeek 订阅资源，然后从用户目录的 `providers.local.json` 读取对应的 endpoint、model 和密钥。密钥只存在子进程环境变量 `HRT_DEEPSEEK_API_KEY` 中。Harness 配置写入系统临时目录，进程结束后删除。桥接脚本只记录资源 ID、容量、结果和请求计数，证据日志会对密钥做替换。

## 边界

- 默认模式是只读 dry-run。
- `--run` 只启动一个固定页、单轮、无工具调用的 Ring 1 设计请求。
- 脚本不会调用 `claim`、`heartbeat`、`release`、`maintain` 或 `probe-providers`。
- 自动续费、付费动作、权限修改、设备动作和源码写入都关闭。
- 如果队列没有 `ready` 资源，或者用户配置缺少 endpoint、model 或密钥，入口立即失败并保持 Harness 不变。

当前能力等级为 A2。DeepSeek 已完成一项受限设计任务，并在未参与调优的基线/候选对照中通过独立字段、范围、权限、动作、管理标记和 unsupported-claim 验收。候选提示仍保留为候选，空文本回执仍是待解决的质量风险。

远端路线、Issue #727 的文字/音频 fast path 进展和本地 A0–A3 证据差异见
[`docs/checkpoints/2027-01-01-github-design-sync.md`](checkpoints/2027-01-01-github-design-sync.md)。资源槽状态只决定是否可以做受限请求，不改变远端设计优先级，也不能把合成 fast path 或 RSI 协议当作真实模型能力。
