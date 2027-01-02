# 上下文预算（T-B1）

本文记录 `kernel/src/budget/` 的估算公式、供应端规则来源、压缩顺序、归档过期策略和已知误差。实现与本文逐条对应，`kernel/tests/budget.rs` 用手算期望值核对。

模块只做纯函数：估算不发起请求，压缩规划不执行编辑，过期规划不删除任何节点，也不读时钟（时间由宿主传入微秒值）。

## 1. 入口

| 函数 | 输入 | 输出 |
|---|---|---|
| `estimate(&RequestShape, &ModelLimits)` | 展开后的检查点路径、本轮注入块、工具目录、请求的输出上限 | `BudgetReport` |
| `plan_compaction(&BudgetReport, &HistoryShape, &CompactionPolicy)` | 估算报告、带编辑标记的历史、策略 | `CompactionPlan`（步骤列表或失败原因） |
| `plan_expiry(&[NodeMeta], &ExpiryPolicy, now_us)` | 归档节点元数据、策略、宿主时间 | `ExpiryPlan` |

任务简报里 `plan_expiry` 的签名只写了 `&[NodeMeta]`。策略和当前时间无法从节点元数据得到，所以实际签名多了 `&ExpiryPolicy` 和 `now_us`。

## 2. 估算公式

### 2.1 文本 token

```
text_tokens(s) = ceil( ascii_bytes(s) / ascii_bytes_per_token
                      + wide_chars(s) / wide_chars_per_token )
```

- `ascii_bytes(s)`：ASCII 标量的 UTF-8 字节数（每个恰为 1 字节）。
- `wide_chars(s)`：其余 Unicode 标量的个数，不看字节数。一个汉字和一个 emoji 各算 1。
- 实现先减去 `1e-9` 再取上整，避免精确整除的结果因浮点误差多算 1。

空串为 0。系数非法（非有限或不大于 0）时 `TextRule::tokens` 返回 `u64::MAX`；`estimate` 会先换成默认系数并在 `notes` 里说明。估算总量使用饱和算术，`total_tokens == u64::MAX` 是上界哨兵，`estimate` 会 fail-closed，即使 `context == u64::MAX` 也判定为不适配，并在 `over_tokens` 中至少报告 1。

结构开销另加：

| 系数 | 含义 | 默认 |
|---|---|---|
| `per_request` | 每次请求一次 | 4 |
| `per_item` | 路径上每个 Responses 项；注入块组成的尾部 user 消息（没有注入块时不收） | 4 |
| `per_block` | 每个内容块，文本块和图片块都算 | 2 |
| `per_tool` | 每个工具定义，另计其序列化 JSON 的文本 token | 2 |

### 2.2 图片 token

```
effective_area = low_edge²                                    detail = low
               = clamp(width × height, min_area, max_area)    detail = high
image_tokens   = min(cap, ceil(effective_area × cap / max_area))
```

- `low`：供应端把图缩进 `low_edge × low_edge`，估算按整格面积计，与原图尺寸无关。
- `high`：面积小于 `min_area` 的图按 `min_area` 计（供应端会放大），大于 `max_area` 的按 `max_area` 计（供应端会缩小）。
- 每张图独立计算。图片 URL 或 base64 不计入文本 token，只收 `per_block`。

DeepSeek 默认值下的手算例子：

| 输入 | 有效面积 | 计算 | 结果 |
|---|---:|---|---:|
| 1024×1024 high | 1,048,576 | ceil(1048576 × 1024 / 1690000) = ceil(635.35) | 636 |
| 512×512 low | 262,144 | ceil(262144 × 1024 / 1690000) = ceil(158.84) | 159 |
| 512×512 high | 295,936 | ceil(295936 × 1024 / 1690000) = ceil(179.31) | 180 |
| 2000×2000 high | 1,690,000 | 封顶 | 1024 |

### 2.3 工具定义 token

```
tool_tokens = per_tool + text_tokens(compact_json(definition))
```

`compact_json` 是 `serde_json::Value::to_string()` 的紧凑序列化。键序随 serde_json 的特性变化，但字节数不变。测试里的固定 schema 是 207 字节：ceil(207 / 3.5) = 60，加 `per_tool` 2，共 62。

### 2.4 预留输出

```
reserved_output = min(request.max_output.unwrap_or(default_output), max_output)
```

推理 token 是否占输出额度没有证据，这里按最保守处理：预留等于请求的输出上限。

### 2.5 分支成本

`RequestShape.path` 是从根到所选检查点的增量链，`anchor` 是本轮出发的检查点在 `path` 里的下标。

| 项 | 含义 |
|---|---|
| `prefix_tokens` | `path[..=anchor]`：与兄弟分支共享的前缀 |
| `delta_tokens` | `path[anchor+1..]`：本分支已提交的增量 |
| `suffix_tokens` | 本轮注入块；提交后成为下一个增量 |
| `incremental()` | `delta_tokens + suffix_tokens`：本分支在共享前缀之外的全部成本 |

`anchor` 为 `None` 时整条路径都是分支。`anchor` 超出路径长度时按最后一段处理，并在 `notes` 里说明。并发兄弟分支共享前缀不等于共享费用，估算不区分缓存命中。

### 2.6 报告

`BudgetReport` 给出：

- `items`：路径上每项的文本、图片、总 token 和所属段。
- `segments`：每个增量的 token 和项数。
- `suffix`、`tools`：注入块和工具目录的逐项明细。
- `sections`：Framing、Prefix、Branch、Suffix、Tools、OutputReserve 六段，各段之和等于 `total_tokens`。
- `input_tokens = total_tokens − reserved_output`。估算使用饱和算术时，`total_tokens == u64::MAX` 是上界哨兵，因此在 `limit == u64::MAX` 时仍判定 `fits = false`，并让 `over_tokens` 至少为 1；其他情况为 `max(0, total_tokens − limit)`。
- `fixed_tokens()`：Framing + Suffix + Tools + OutputReserve。压缩只编辑路径，注入块和这些部分一样动不了。

## 3. 模型上限与系数

| 字段 | deepseek-flash | minimax-m4 |
|---|---:|---:|
| `context` | 1,000,000 | 1,000,000 |
| `max_output` | 32,000 | 256,000 |
| `default_output` | 2,048 | 2,048 |
| `image.low_edge` | 512 | 504 |
| `image.min_area` | 295,936（544²） | 0 |
| `image.max_area` | 1,690,000（1300²） | 1,658,944（1288²） |
| `image.cap` | 1,024 | 1,024 |
| `text` 系数 | 3.5 / 1.0 / 4 / 4 / 2 / 2 | 同左 |

`ModelLimits::preset(name)` 接受 `deepseek`、`deepseek-flash`、`deepseek-v4.1-flash`、`deepseek-v4.1-flash-eco-1214`、`minimax-m4`、`minimax_m4`、`m4`，大小写不敏感。

`deepseek-v4.1-flash-eco-1214` 单独使用 1,000,000 的上下文预算和 384,000 的输出上限。默认仍预留 2,048，文本和图像暂用上表的 DeepSeek 估算规则。宿主优先使用 Trigger 的 `inference.max_output`，缺省时取所选路由的 `max_output`，两者都受实际预算限制。这里的数值是本地规划参数。短请求可以验证接口接受输出选项，不能据此推断长上下文和完整长输出的可用性。

覆盖方式：

- `ModelLimits::with_overrides(&json)`：在预设之上合并一个 JSON 对象，对象逐字段合并，其余类型整体替换；未知字段报错。
- 所有类型都实现 `Serialize` / `Deserialize`，缺省字段取默认值（DeepSeek 预设）。直接反序列化 `{"context":123}` 得到的是“默认预设 + context 123”。
- `validate()` 检查系数和上限：`low_edge > 0`、`cap > 0`、`max_area > 0` 且 `min_area <= max_area`（`min_area = 0` 仍表示没有放大下限）。零 `cap` 或零 `low_edge` 不会被当作免费图片：`HostConfig::check` 拒绝该 `budget.model`，直接对非法 `ImageRule` 调用 `tokens` 返回 `u64::MAX`，`estimate` 则换成默认图片规则并在 `notes` 里写出原因。

## 4. 供应端假设

估算公式用于本地规划。实际模型版本、代理和计费规则可能改变图片缩放与分词。请根据实际回复中的用量校准，保留安全余量。

## 5. 压缩规划

`plan_compaction` 在预算足够时返回空规划。超出时按固定顺序尝试四种移动，每种移动一旦投影总量回到上限内就停，释放不了 token 的移动不出现在规划里。`total_tokens == u64::MAX` 且 `fits == false` 时按上界哨兵处理：饱和算术可能掩盖了比 `u64::MAX` 更大的真实成本，所以无论 `limit` 是否为 `u64::MAX`（包括 `limit < u64::MAX` 的小窗口）都在任何移动之前停止，返回空步骤、`OverBudget` 和 `after_tokens = total_tokens`，并保留 `notes` 里的哨兵说明；不会按已知项成本从哨兵里扣减后误报 `Fits`，也不会发出删除、编辑或截断。

| 顺序 | 步骤 | 做什么 | 授权 |
|---|---|---|---|
| 1 | `DropImages` | 最旧优先丢弃未固定图片。纯图片项用 `Delete`；图文混合项用 `Edit(1, 原文 + "\n" + 标记)`，文字保留 | Delete 或 Edit |
| 2 | `DeleteItems` | 最旧优先删除 `deletable` 项；工具调用与结果连同夹在中间的可删项作为一个区间删除，中间夹着不可删项时整对保留 | Delete |
| 3 | `EditSegments` | 当前成本超过 `segment_limit` 的段，最旧优先，把段内可压缩项的每个连续区间用一次 `Edit(n, 占位)` 换成一个占位消息；一对调用与结果只有整对落在同一个连续区间里才压缩 | Edit |
| 4 | `Truncate` | 整段删除最旧的可删段，跳过不可删的段继续；最新 N 项所在的段不删 | Delete，**仅宿主** |
| — | 失败 | 返回 `Failure`，不静默截断 | — |

每一步是一次 `Archive::edit` 调用：操作共用一个从零开始的游标，需要跳过保留项时先发 `Keep(n)`，相邻的删除合并成 `Delete(n)`，一次 `Edit(n, text)` 把 n 个单位换成一个消息，尾部不提及即保留。`Authorization { privilege, required, host_only }` 由该步实际携带的操作推出：`privilege` 是 Delete、Edit、DeleteAndEdit 或 None，`required` 表示执行者要持有该检查点的上下文编辑授权（Ring 0 默认有，Ring 1 按授权，Ring 2 没有），`host_only` 只在 `Truncate` 上为真。

各项的标记：

| 标记 | 效果 |
|---|---|
| `role` 为 System / Developer | 任何步骤都不动（`history.rs` 会以 `Protected` 拒绝） |
| `pinned`，或项内任一图片 `pinned` | 任何步骤都不动 |
| 工具项 | 调用与结果必须在同一个 `Edit` / `Delete` 区间里一起被压缩或删除，要么都保留；没有 `call_id` 的工具项永不移除 |
| `deletable`（默认 true） | 为 false 时步骤 1、2 不删；步骤 3 的压缩和步骤 4 的截断仍可处理 |
| 占位项 | 步骤 2、3 不再处理；步骤 4 可随所在段一起截掉 |
| `keep_recent_items` | 任何步骤都不动最新的 N 项，截断也一样 |

**区间不拆对。** `history.rs` 的 `validate_pairs` 会以 `Unpaired` 拒绝“调用留下、结果被替换”这类编辑，所以规划器保证每个 `Edit` / `Delete` 区间对任何 `call_id` 要么包含整对，要么一个都不包含。步骤 2 和步骤 3 因此会放弃被不可删项隔开的配对。`commit` 另有一道检查：某一步若会拆对，整步不发出，原因写进 `CompactionPlan.notes`；正常情况下 `notes` 为空，测试断言它从不触发。

对任务简报的几处理解：

- **“按累积量截断”** 理解为整段删除最旧的可删段。它不要求 `deletable`，因为它是宿主“清空某一段时间的上下文”，所以标为仅宿主。含固定项或受保护项的段不删，绕过后继续看后面的段。相邻的多个可删段若共享跨段工具对，按同一连续删除区间成组判定：只有区间内所有工具成员都在该区间内时才整组删除；若有伙伴落在不可删段或最新 N 项内，则跳过起点段后继续检查后面的段。
- **步骤 3 不要求 `deletable`。** 步骤 2 会删光可删项，如果压缩也只处理可删项，步骤 3 永远无事可做。压缩留下占位而不是直接丢弃，宿主随后可以用摘要替换占位。不允许时关闭 `policy.edit_segments`。
- **`drop_images = false`** 表示本次规划不许丢图：步骤 2–4 也不碰含图片的项。
- **压缩占位不是摘要。** 规划器不调用模型，`placeholder` 模板只生成形如 `[compacted segment 2: 1 items, ~292 tokens]` 的占位，保留来源段号。

失败原因：

| `Failure` | 含义 |
|---|---|
| `ShapeMismatch { report_items, history_items }` | 报告与历史的项数或每项块数不一致 |
| `OverBudget { over_by, fixed_tokens, blockers }` | 移除所有可移除项后仍超出。`blockers` 列出 `PolicyDisabled`、`Pinned`、`Protected`、`Unpaired`、`Recent`、`Undeletable` 及各自的项数和 token |

## 6. 归档过期

`ExpiryPolicy { max_age_us, max_bytes, keep_pinned }`，时间单位是微秒。

1. **年龄**：先淘汰 `now_us − created_us` 严格大于 `max_age_us` 的节点。恰好等于上限的保留。
2. **体积**：保留字节严格大于 `max_bytes` 时继续淘汰最旧的节点，直到不超过。恰好等于上限时不淘汰。
3. **祖先规则**：检查点靠父链展开，节点只有在全部后代都已淘汰后才能淘汰。
4. **固定**：`keep_pinned = true`（默认）时，固定节点及其全部祖先永不淘汰。字节目标因此达不到时，`over_bytes` 给出剩余超出量。
5. `keep_pinned = false` 时固定节点按普通节点处理。
6. 父节点不在切片里时按根处理；重复 id 只取第一条。
7. **父链畸形的节点永不淘汰。** 父链走不到根的节点（成环、环的下游、自父）列在 `ExpiryPlan.malformed` 里，与 `keep_pinned` 无关。

`ExpiryPlan` 给出淘汰列表（顺序、字节、原因）、保留字节、保留节点数、`over_bytes`、保留的固定节点和畸形节点。规划不删除任何东西。

## 7. 已知误差

- **文本启发式不是分词器。** 归档里的 DeepSeek 实测是 `kernel/benchmarks/deepseek-symbols.jsonl` 的 36 条正式记录（三种请求各 12 次，输入 token 恒为 77 / 90 / 88；记录只保存 `kind`、`deltas`、`jobs_us`、`done_us`、`input_tokens`、`output_tokens`、`same_socket`、`valid` 八个字段，不含请求体；原先用于还原请求体的示例已不在仓库，无法复算），另有 `deepseek-symbols-pilot.jsonl` 的 17 条预试记录（全部 `valid: false`，输入 343–357 token，请求体没有归档，无法复算）。把 `instructions` 算作文本、不计 `tool_choice=none` 的工具定义时：

  | 样本 | 文本字节 | 估算 | 实测 | 偏差 |
  |---|---:|---:|---:|---:|
  | lines | 256 | 88 | 77 | +14% |
  | macro | 279 | 94 | 90 | +4% |
  | symbols | 323 | 107 | 88 | +22% |

  三种请求都是 77–90 token 的短请求，结构开销占比很高。若供应端把那份 223 字节的 `tg` 工具定义也计入输入，估算会再高 66 token，偏差会到 +78% ~ +100%。哪一边更接近真实，证据里没有答案。
- **没有长上下文、代码、JSON、中文占比高的实测。** 系数是按“宁可高估”的方向选的保守初值，不是测量值。
- **结构开销没有供应端文档。** `per_request`、`per_item`、`per_block`、`per_tool` 是初值。
- **图片换算率是假设**（第 4 节）。小图的放大、low 的下限、M4 的全部图片参数都未核对。
- **上下文与输出上限可能偏高或偏低。** 偏高会提前触发压缩，偏低的真实上限会让请求被供应端拒绝；宿主应按实际模型覆盖。
- **估算不区分缓存命中**，也不计费用和时延。
- **压缩占位的成本按模板长度估算**，实际摘要由宿主提供，长度可能不同。
- **分支成本按 token 计。** 并发兄弟分支共享前缀，但各自仍为前缀付费，除非供应端缓存命中。

## 8. 与既有实现的关系

- `kernel/src/history.rs`：`Op` 的游标语义、零长度和越界拒绝（`Invalid`）、system/developer 保护（`Protected`）、调用与结果配对校验（`Unpaired`）是规划器的硬约束。`budget::Op` 与 `history::Op` 同形，启用 `sqlite` 特性时可直接转换。
- **配对判据由调用方保证。** `history.rs` 按 JSON `type`（`function_call`、`custom_tool_call`、`tool_search_call` 及其输出）配对，规划器只认 `Role::ToolCall` / `Role::ToolResult` 加 `call_id`，不看工具族。调用方必须把三类工具项都映射成这两个 `Role`，映射错的项会被当成普通项。
- `kernel/src/prompt.rs`：`CachePoint::items()` 展开所选路径，核心工具作为顶层 `tools` 发送，注入块组成一条尾部 user 消息。`RequestShape` 按这个结构描述请求。
- `kernel/src/inference.rs`：Compact / Symbols 协议会加 `instructions`，并在工具非空时带 `tools` 和 `tool_choice: none`。估算是否计入这些由调用方决定：把 `instructions` 作为注入文本块传入就计入，工具放进 `RequestShape.tools` 就计入。

## 9. 测试

`kernel/tests/budget.rs` 共 33 项：

- 文本、图片、工具、预留输出、分支成本的手算期望值。
- 恰好等于上限与超出 1 的边界。
- 饱和总量（`total_tokens == u64::MAX` 且 `fits == false`）在 `limit == u64::MAX` 与较小窗口（`limit < u64::MAX`）下均 fail-closed：报告 `fits = false`，压缩规划为空步骤、`after_tokens == u64::MAX`、`OverBudget`，不发出删除。
- 压缩四步的固定顺序、每步的操作、释放量、投影总量和授权标记。
- 固定、受保护、工具配对、`keep_recent_items`、关闭策略、形状不一致、失败原因。
- 过期规划的年龄、体积两个维度，固定节点及其祖先，后代规则，环和重复 id。
- 400 组随机形状：每步操作按 `history.rs` 的游标语义重放后，固定项和受保护项从未离开，工具调用与结果始终成对，投影总量等于重放后的真实成本，且四种移动和三种结局都出现过。
- 800 组随机配对历史（相邻、被不可压缩项隔开、嵌套）：每个 `Edit` / `Delete` 区间对任何 `call_id` 要么包含整对，要么一个都不包含，安全网从未触发。
- 复核报告的复现形状：调用与结果之间夹着固定项时，只压缩长文本项，整对保留。
- `fixed_tokens` 含注入块；截断遵守 `keep_recent_items`；空路径上的 `anchor` 文案；父链畸形的节点不淘汰。
- 启用 `sqlite` 时，把规划出的操作逐条交给 `Archive::edit` 执行：固定夹具、复核复现形状，以及 150 组随机配对历史（覆盖三种工具族），断言没有 `Unpaired`。
