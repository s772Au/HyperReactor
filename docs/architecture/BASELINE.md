# HyperReactor 架构基线（第二阶段）

> 本文件是新增的架构基线，与仓库原有的 `docs/BASELINE.md`（公开快照说明）不是同一份文档。基线固定为下列提交；所有静态数字由 `scripts/architecture_baseline.py --rev 42158a9acd06fde15db050d1594824922a991d4d` 从固定提交的导出树计算，动态数字来自本机实测命令。

## 0. 基线与复算方式

- **固定基线提交：`42158a9acd06fde15db050d1594824922a991d4d`**（完整 SHA）。提交时间 `2026-12-30T22:15:55+08:00`，标题 `Cover text-only late round at archive conflict commit (#478)`。
- 分支：`docs/phase2-baseline`（独立 worktree），固定基线提交 HEAD 见上。
- 抓取记录：首次 `git fetch origin` 完成于 `2026-12-30 22:10:50 +08:00`，当时 origin/main=`1cdec06b876570e4f2e3e31ef3594b4859ad9a7b`；采集期间上游合入 #478（22:15:55），再次 fetch 完成于 `2026-12-30 22:17:52 +08:00`，origin/main=`42158a9…`，随后 `git merge --ff-only origin/main`，HEAD 与 origin/main 相同，`git rev-list --left-right --count origin/main...HEAD` 输出 `0 0`。采集结束时共享 ref 被其他工作树推进（观测到 `3a7eeb67f3574dd965e3d8443a6807ea2e1bea94`），本基线不再追新，所有数据均对应 HEAD `42158a9…`。
- 路径占用核对（动工前与 fetch 后各一次，`gh pr list --state open --json files`）：开放 PR 由 44 个变为 46 个，均未占用 `docs/architecture/**` 或 `scripts/architecture_baseline.py`；`docs/ARCHITECTURE.md` 被开放 PR #460 占用，本交付未修改任何既有文档或生产代码。
- 静态复算：在含本脚本的 PR 分支仓库根运行 `python scripts/architecture_baseline.py --rev 42158a9acd06fde15db050d1594824922a991d4d --out <path.json>`（Python 3.11+，仅标准库）。脚本用 `git archive` 导出固定提交到临时目录后统计，不依赖当前 worktree 的 `.git` 文件，也不在 JSON 记录绝对路径；不依赖网络。不带 `--rev` 时扫描当前检出（`--root` 或脚本所在仓库根），此时会包含本 PR 新增的文档与脚本，数值与基线表不同。动态复算命令见第 5、7 节。

### Cargo.lock / package-lock 关键版本

- `kernel/Cargo.toml`：包 `hyperreactor-kernel 0.1.0`，edition 2024，`publish = false`，Apache-2.0。`kernel/Cargo.lock` 共 **83** 个 package。
- 关键锁定版本：serde `1.0.230`、serde_json `1.0.157`、rusqlite `0.44.0`（bundled/hooks/limits）、libsqlite3-sys `0.41.0`、ureq `3.6.0`、native-tls `0.2.18`、zune-jpeg `0.5.17`、jpeg-encoder `0.7.1`、png `0.18.1`、base64 `0.22.1` 与 `0.23.1`（两个版本并存；直接依赖为 0.22.1）、foldhash `0.2.0`、windows-sys `0.61.2`、hashlink `0.12.3`、flate2 `1.2.0`、crc32fast `1.5.6`；macOS 侧还有 core-foundation `0.10.1`、security-framework `3.7.0`，Linux/跨平台 TLS 有 openssl-sys `0.9.118`。
- `package-lock.json`：lockfileVersion 3；根 devDependency `playwright-core ^1.66.0` 锁定为 `1.66.0`（engines node >= 20）；package.json 除它之外无其他依赖。本机 Node v24.20.0 / npm 11.19.0；CI 固定 Node 24。

## 1. 模块树与目录规模

`kernel/src/lib.rs` 共声明 **45** 个顶层模块（全部 `pub mod`，0 条 `pub use`）。其中 6 个受门控：`browser`（feature=browser-host）、`history` 与 `sql_source`（feature=sqlite）、`resident`（feature=ureq）、`isolation` 与 `managed`（cfg(windows)）。其余 39 个在 Windows 上无条件编入库。

源码文件分类（`kernel/src` 共 159 个 `.rs`，160,635 原始行 / 6,470,192 字节；内联测试块估算 13,558 行，非测试行 147,077 行）：

| 类别 | 文件 | 字节 | 原始行 | 内联测试估算 | 非测试行 | 说明 |
|---|---:|---:|---:|---:|---:|---|
| `library-module` | 153 | 6,167,834 | 154,301 | 13,222 | 141,079 | 45 个 lib.rs 声明模块及其目录内文件 |
| `root-lib` | 1 | 34,322 | 942 | 0 | 942 | `kernel/src/lib.rs` 根项与测试 |
| `bin-target` | 1 | 185,931 | 3,848 | 336 | 3,512 | `kernel/src/bin/hr-host.rs`（唯一 bin 目标） |
| `bin-path-module` | 3 | 81,658 | 1,533 | 0 | 1,533 | `audio_request_cli.rs`、`goals_cli.rs`、`voice_query_cli.rs`，由 `bin/hr-host.rs` 通过 `#[path]` 引入，不属于库模块树 |
| `included-text` | 1 | 447 | 11 | 0 | 11 | `managed_roi.rs`，由 `managed.rs` 用 `include_str!` 嵌入文本 |

目录规模（排除 `.git`、`target`、`node_modules`；字节为文件实际大小，文本行数仅统计可 UTF-8 解码的文本文件）：

| 目录/桶 | 文件数 | 字节 | 文本行数 |
|---|---:|---:|---:|
| .github/ | 4 | 2,734 | 84 |
| browser/ | 15 | 269,373 | 7,326 |
| desktop/ | 3 | 30,598 | 655 |
| docs/ | 54 | 1,920,164 | 11,929 |
| kernel/benchmarks（回放夹具） | 2 | 11,632 | 53 |
| kernel/examples（示例） | 43 | 580,968 | 15,439 |
| kernel/其他（Cargo.toml/lock） | 3 | 20,907 | 68 |
| kernel/src（生产库+bin） | 159 | 6,470,192 | 160,635 |
| kernel/tests（测试） | 297 | 10,351,936 | 226,401 |
| research/ | 12 | 42,345 | 911 |
| 仓库根文件 | 12 | 57,022 | 473 |

说明：上表按 `--rev 42158a9` 导出树计算；基线没有 `scripts/` 目录。当前 PR 分支/HEAD 另含本文件 `docs/architecture/BASELINE.md` 与 `scripts/architecture_baseline.py`，直接扫描当前检出会得到 docs 多 1 个文件、`scripts/` 独立桶（1 文件）、root 12 个文件（排除 `.git` 文件），不应与基线表混用。`docs/` 含 3 个非文本/二进制文件（图片）；`kernel/other` 为 `Cargo.toml`、`Cargo.lock`、`.gitignore`；根文件含 README、package*.json、ROADMAP、SECURITY 等。

### 顶层模块规模与公开项计数（按原始行降序；共 45 个）

| 顶层模块 | 门控 | 文件 | 原始行 | 内联测试估算 | 非测试行 | 主要 pub 项（fn/struct/enum/trait/const/use） |
|---|---|---:|---:|---:|---:|---|
| `host` | — | 33 | 55,880 | 3,936 | 51,944 | fn:706, struct:162, enum:49, trait:5, const:46 |
| `contract` | — | 13 | 9,453 | 67 | 9,386 | fn:165, struct:56, enum:32, trait:2, const:47 |
| `media` | — | 9 | 7,446 | 1,063 | 6,383 | fn:142, struct:42, enum:25, const:23, mod:9 |
| `managed` | windows | 3 | 5,963 | 1,301 | 4,662 | fn:103, struct:19, enum:20, const:1, type:1 |
| `obs` | — | 9 | 5,799 | 236 | 5,563 | fn:75, struct:50, enum:5, const:5, use:6 |
| `macros` | — | 8 | 5,680 | 136 | 5,544 | fn:141, struct:50, enum:23, trait:6, const:15 |
| `transport` | — | 10 | 5,416 | 1,213 | 4,203 | fn:73, struct:24, enum:8, trait:2, const:2 |
| `history` | feature = "sqlite" | 1 | 4,970 | 223 | 4,747 | fn:98, struct:16, enum:9, const:2, use:1 |
| `security` | — | 11 | 4,909 | 448 | 4,461 | fn:77, struct:20, enum:15, const:16, use:10 |
| `adapter` | — | 7 | 4,103 | 1,218 | 2,885 | fn:51, struct:24, enum:13, trait:1, const:3 |
| `triggers` | — | 1 | 3,857 | 0 | 3,857 | fn:54, struct:7, enum:7, const:1, crate:67 |
| `harness` | — | 1 | 3,361 | 0 | 3,361 | fn:32, struct:2, enum:5, crate:5 |
| `targets` | — | 1 | 2,848 | 926 | 1,922 | fn:23, struct:13, enum:5, trait:1, crate:16 |
| `request_cache` | — | 1 | 2,783 | 0 | 2,783 | fn:76, struct:20, enum:8, trait:1, const:3 |
| `isolation` | windows | 2 | 2,721 | 597 | 2,124 | fn:26, struct:10, enum:3, const:5, use:1 |
| `archive_host` | — | 1 | 2,705 | 73 | 2,632 | fn:88, struct:4, enum:3, const:3, crate:25 |
| `prompt` | — | 1 | 2,589 | 270 | 2,319 | fn:30, struct:4, enum:7, const:3, crate:64 |
| `tools` | — | 2 | 2,455 | 0 | 2,455 | fn:45, struct:6, enum:5, use:1, type:2 |
| `budget` | — | 6 | 2,332 | 0 | 2,332 | fn:53, struct:25, enum:11, use:5, crate:7 |
| `browser` | feature = "browser-host" | 5 | 2,064 | 0 | 2,064 | fn:2, mod:1 |
| `native` | — | 1 | 1,464 | 71 | 1,393 | fn:14, struct:4, enum:2, crate:2 |
| `pool` | — | 1 | 1,417 | 126 | 1,291 | fn:27, struct:6, enum:7, crate:2 |
| `tracking` | — | 2 | 1,321 | 27 | 1,294 | fn:23, struct:12, enum:2, trait:3, const:1 |
| `checkpoint` | — | 1 | 1,234 | 0 | 1,234 | fn:16, struct:42, enum:3, const:8, type:2 |
| `operator` | — | 1 | 1,221 | 0 | 1,221 | fn:8, struct:1, enum:1, const:5 |
| `signals` | — | 1 | 1,180 | 397 | 783 | fn:16, struct:3, enum:1, crate:17 |
| `sql_source` | feature = "sqlite" | 1 | 1,180 | 81 | 1,099 | fn:40, struct:8, enum:4, const:6, type:1 |
| `frames` | — | 3 | 957 | 50 | 907 | fn:25, struct:4, use:2, crate:5 |
| `admission` | — | 1 | 834 | 33 | 801 | fn:17, struct:2, enum:1, crate:17 |
| `voice` | — | 1 | 794 | 137 | 657 | fn:42, struct:7, enum:4, const:9, crate:2 |
| `stream_drain` | — | 1 | 761 | 0 | 761 | fn:32, struct:8, enum:2, trait:1, const:2 |
| `timing` | — | 1 | 727 | 72 | 655 | fn:28, struct:15, enum:2, crate:1 |
| `resident` | feature = "ureq" | 1 | 718 | 191 | 527 | fn:6, struct:4 |
| `wait` | — | 1 | 604 | 0 | 604 | fn:11, struct:2, enum:3, type:1 |
| `change` | — | 1 | 595 | 238 | 357 | fn:21, struct:5, enum:3, const:5 |
| `programs` | — | 1 | 405 | 0 | 405 | fn:11, struct:3, enum:1, crate:10 |
| `field_acl` | — | 1 | 282 | 14 | 268 | fn:3, struct:1, const:5, crate:6 |
| `entries` | — | 1 | 262 | 0 | 262 | fn:9, struct:2, enum:2, const:2, crate:10 |
| `input` | — | 1 | 229 | 0 | 229 | fn:5, struct:2, enum:4 |
| `vision` | — | 1 | 197 | 0 | 197 | fn:6, struct:3, enum:1, crate:5 |
| `inference` | — | 1 | 191 | 78 | 113 | fn:3, struct:1, enum:2, crate:1 |
| `roi` | — | 1 | 191 | 0 | 191 | fn:9, struct:2, crate:2 |
| `executor` | — | 1 | 121 | 0 | 121 | fn:3 |
| `content_class` | — | 1 | 56 | 0 | 56 | fn:6, struct:1, const:5 |
| `testing` | — | 1 | 26 | 0 | 26 | fn:4, struct:1 |

说明：内联测试估算仅覆盖 `#[cfg(test)] mod … { … }` 块（见第 3 节口径）；`host` 一个模块占 55,880 原始行（34.9% 的模块源码）。

## 2. 模块依赖图

### 口径

- 解析范围：`kernel/src` 中属于库模块树的 153 个文件。先剥离注释与字符串/字符字面量，再按 token 跟踪 `mod name { … }` 内联模块栈，解析 `crate::…` 与 `super::…` 链；只保留不同顶层模块之间的边。边权 = 路径出现次数（同一路径的文本出现次数，不是运行时调用次数）；`crate`/`super` 分列。
- 不计入：`lib.rs` 根作用域（根对模块的引用多为裸 `use module::…`，脚本只统计 crate/super 路径）、`bin/`（独立 crate，不属于库图）、`#[path]` 辅助文件、宏展开生成的代码、裸路径引用。`super::` 解析按文件模块路径与内联 `mod` 栈推断，未做宏展开；局部对 `super` 的调用若以宏拼接形式出现会漏计。
- 结果：**153 条有向边**（45 个模块中 44 个至少有一条出边或入边，唯一无边模块是 `testing`；权重最大为 host→contract 100、host→checkpoint 58、host→prompt 57、host→history 46、host→inference 39、host→voice 39）。**21 对双向边**。**2 个强连通分量（大小>1）**：一个包含 **23 个模块**（archive_host, budget, checkpoint, contract, entries, frames, harness, history, host, inference, macros, managed, media, pool, programs, prompt, request_cache, signals, stream_drain, targets, timing, tools, triggers），另一个为 `{isolation, native}`（2 个）；其余 20 个模块为单点 SCC。也就是说 45 个模块中有 25 个处于相互可达的环内。

### 强耦合子图（Mermaid；显示权重≥3 或属于双向对的 98 条边；完整 153 条边见脚本 JSON 的 `dependencies.edges`；45 个模块中唯一无边模块 `testing` 未画，图中共 44 个节点）

```mermaid
flowchart LR
  adapter
  admission
  archive_host
  browser
  budget
  change
  checkpoint
  content_class
  contract
  entries
  executor
  field_acl
  frames
  harness
  history
  host
  inference
  input
  isolation
  macros
  managed
  media
  native
  obs
  operator
  pool
  programs
  prompt
  request_cache
  resident
  roi
  security
  signals
  sql_source
  stream_drain
  targets
  timing
  tools
  tracking
  transport
  triggers
  vision
  voice
  wait
  archive_host -->|7| checkpoint
  archive_host -->|6| harness
  archive_host -->|5| history
  archive_host -->|5| sql_source
  browser -->|3| frames
  checkpoint -->|3| content_class
  checkpoint -->|14| contract
  checkpoint -->|4| entries
  checkpoint -->|1| prompt
  checkpoint -->|12| triggers
  contract -->|3| change
  contract -->|10| checkpoint
  contract -->|5| prompt
  contract -->|1| triggers
  entries -->|2| tools
  executor -->|3| contract
  harness -->|4| budget
  harness -->|10| checkpoint
  harness -->|14| history
  harness -->|3| prompt
  harness -->|10| triggers
  history -->|4| checkpoint
  history -->|3| harness
  history -->|10| prompt
  history -->|4| triggers
  host -->|10| adapter
  host -->|23| archive_host
  host -->|10| budget
  host -->|58| checkpoint
  host -->|13| content_class
  host -->|100| contract
  host -->|9| entries
  host -->|20| harness
  host -->|46| history
  host -->|39| inference
  host -->|23| macros
  host -->|5| managed
  host -->|17| media
  host -->|6| native
  host -->|29| obs
  host -->|4| pool
  host -->|57| prompt
  host -->|10| roi
  host -->|2| signals
  host -->|9| sql_source
  host -->|1| stream_drain
  host -->|7| targets
  host -->|13| timing
  host -->|15| tools
  host -->|12| tracking
  host -->|15| transport
  host -->|18| triggers
  host -->|39| voice
  inference -->|1| host
  inference -->|1| prompt
  isolation -->|1| native
  macros -->|8| checkpoint
  macros -->|9| contract
  macros -->|3| inference
  managed -->|3| frames
  managed -->|4| host
  managed -->|4| triggers
  media -->|1| host
  media -->|3| roi
  native -->|6| isolation
  operator -->|4| host
  pool -->|4| wait
  programs -->|3| entries
  prompt -->|5| checkpoint
  prompt -->|19| contract
  prompt -->|2| harness
  prompt -->|3| host
  prompt -->|7| inference
  prompt -->|3| tools
  prompt -->|3| triggers
  resident -->|3| triggers
  signals -->|8| contract
  signals -->|2| host
  signals -->|4| media
  signals -->|1| triggers
  stream_drain -->|1| host
  targets -->|17| checkpoint
  targets -->|1| host
  tools -->|3| entries
  tools -->|3| frames
  tools -->|1| host
  tools -->|4| input
  tools -->|6| targets
  tools -->|3| tracking
  tools -->|15| triggers
  triggers -->|4| change
  triggers -->|7| contract
  triggers -->|3| entries
  triggers -->|1| harness
  triggers -->|6| prompt
  triggers -->|5| roi
  triggers -->|8| signals
  triggers -->|9| tools
```

### 双向强耦合对（21 对，按双向总权重降序）

| 模块对 | 双向权重 | 明细 |
|---|---:|---|
| `host` ↔ `prompt` | 60 | host→prompt 57; prompt→host 3 |
| `host` ↔ `inference` | 40 | host→inference 39; inference→host 1 |
| `checkpoint` ↔ `contract` | 24 | checkpoint→contract 14; contract→checkpoint 10 |
| `contract` ↔ `prompt` | 24 | contract→prompt 5; prompt→contract 19 |
| `tools` ↔ `triggers` | 24 | tools→triggers 15; triggers→tools 9 |
| `host` ↔ `media` | 18 | host→media 17; media→host 1 |
| `harness` ↔ `history` | 17 | harness→history 14; history→harness 3 |
| `host` ↔ `tools` | 16 | host→tools 15; tools→host 1 |
| `harness` ↔ `triggers` | 11 | harness→triggers 10; triggers→harness 1 |
| `host` ↔ `managed` | 9 | host→managed 5; managed→host 4 |
| `prompt` ↔ `triggers` | 9 | prompt→triggers 3; triggers→prompt 6 |
| `signals` ↔ `triggers` | 9 | signals→triggers 1; triggers→signals 8 |
| `contract` ↔ `triggers` | 8 | contract→triggers 1; triggers→contract 7 |
| `host` ↔ `targets` | 8 | host→targets 7; targets→host 1 |
| `inference` ↔ `prompt` | 8 | inference→prompt 1; prompt→inference 7 |
| `isolation` ↔ `native` | 7 | isolation→native 1; native→isolation 6 |
| `checkpoint` ↔ `prompt` | 6 | checkpoint→prompt 1; prompt→checkpoint 5 |
| `entries` ↔ `tools` | 5 | entries→tools 2; tools→entries 3 |
| `harness` ↔ `prompt` | 5 | harness→prompt 3; prompt→harness 2 |
| `host` ↔ `signals` | 4 | host→signals 2; signals→host 2 |
| `host` ↔ `stream_drain` | 2 | host→stream_drain 1; stream_drain→host 1 |

重点：`host` 与 `prompt`(57/3，总 60)、`host` 与 `inference`(39/1，总 40)、`checkpoint` 与 `contract`(14/10，总 24)、`contract` 与 `prompt`(5/19，总 24)、`tools` 与 `triggers`(15/9，总 24)、`host` 与 `media`(17/1，总 18)、`harness` 与 `history`(14/3，总 17)、`host` 与 `tools`(15/1，总 16)、`harness` 与 `triggers`(10/1，总 11) 等；`host` 与 8 个模块双向（prompt, inference, media, tools, managed, targets, signals, stream_drain）。`isolation` ↔ `native` 为 Windows-only 小环。

### 外部依赖与 feature 门控

`kernel/Cargo.toml` 直接依赖（`windows-sys` 仅 cfg(windows)）：

| crate | 版本要求 | optional | features | 目标条件 |
|---|---|---|---|---|
| `base64` | 0.22.1 | yes | — | — |
| `foldhash` | 0.2.0 | no | — | — |
| `jpeg-encoder` | 0.7 | yes | — | — |
| `png` | 0.18.1 | yes | — | — |
| `rusqlite` | 0.44 | yes | bundled, hooks, limits | — |
| `serde` | 1 | no | derive | — |
| `serde_json` | 1 | no | — | — |
| `ureq` | 3.6.0 | yes | native-tls-no-default | — |
| `zune-jpeg` | 0.5 | yes | std | — |
| `windows-sys` | 0.61.2 | no | Win32_Foundation, Win32_System_Threading, Win32_Security, Win32_Security_Isolation, Win32_Security_Authorization, Win32_System_Diagnostics_ToolHelp, Win32_System_JobObjects, Win32_System_Pipes, Win32_System_Memory | cfg(windows) |

features 表（Cargo.toml 原文）：`default = ["browser-host", "ureq"]`；`ureq = ["dep:ureq"]`；`sqlite = ["dep:rusqlite"]`；`browser-host = ["sqlite", "dep:zune-jpeg", "dep:base64", "dep:jpeg-encoder", "dep:png"]`。展开后：default → base64, jpeg-encoder, png, rusqlite, ureq, zune-jpeg；browser-host → base64, jpeg-encoder, png, rusqlite, zune-jpeg；sqlite → rusqlite；ureq → ureq。**在依赖集合意义上，default 与 --all-features 相同**（三个 feature 全部启用），区别只是 feature 名集合。

源码中按行统计的 `#[cfg(...)]`（同一行多个 feature 会分别计数；含测试与非库文件）：`kernel/src` 共 493 个 cfg 属性行，其中 `test` 107、`windows` 91、`unix` 1；feature 出现次数为 sqlite **268**、browser-host **28**、ureq **6**。`kernel/tests` 共 217 个 cfg 属性行，windows **102**，feature 出现次数 sqlite **74**、browser-host **39**、ureq **1**。按模块看 sqlite 门控主要分布在 `host`（200）、`harness`（26）、`(root)`（16）、`prompt`（14）、`resident`（10）、`budget`（2）；browser-host 门控在 `host`（11）、`media`（10）、`adapter`（4）、`(root)`（1）、`contract`（1）、`history`（1）；ureq 门控在 `(root)`（3）与 `transport`（3）。`#[cfg(feature=...)]` 位置统计见脚本 JSON 的 `features.cfg_feature_gates_by_feature`。

粗略外部 crate 路径引用（`ident::` 计数，去注释/字符串；derive 宏与只经宏使用的不计）：serde_json 447、serde 84、rusqlite 37、ureq 29、windows-sys 10、base64 8、zune-jpeg 4、foldhash 2、jpeg-encoder 2、png 2。其中 serde_json 引用 197 处在 host 模块、30 处在 contract；ureq 25/29 在 transport。

## 3. 主要文件规模

### 口径与限制

- **原始行**：按 `splitlines()` 计数（含空行与注释）；**字节**：UTF-8 文件大小；**非测试行** = 原始行 − 内联测试块估算行。
- **内联测试块估算**：对每个 `#[cfg(test)]` 属性后紧邻的 `mod … { … }`，在剥离注释/字面量后用花括号配对取范围，从属性行计到块结束行。全 src 中 `#[cfg(test)]` 属性行共 100 个；该口径不含 `#[cfg(test)]` 修饰的单个函数/`use`、`#[cfg(all(test, …))]` 或非 mod 的测试代码，可能低估；测试块内的生产辅助代码也被算作测试行。估算模块文件 13,222 行 + bin 336 行 = 13,558 行（占 src 原始行 8.44%）。
- **生产代码** = `kernel/src` 全部 `.rs`（含 lib.rs、bin、#[path]/include 辅助文件）；**测试代码** = `kernel/tests` 下 .rs 文件 + `kernel/src` 内联测试估算。`kernel/tests` 共有 168 个顶层集成测试目标（`tests/*.rs`，与 `cargo metadata` 的 test target 数一致）、95 个辅助 .rs 文件，以及 fixtures；共 297 个文件（276 个文本），226,401 行。
- **示例**：32 个 Cargo example 目标 = 29 个 `kernel/examples/*.rs` + 3 个目录目标（`av_decision/main.rs`、`duplex_intent/main.rs`、`motion_sensor/main.rs`）；`workers/` 是辅助目录，不是 example 目标。6 个 example 声明 required-features：history_probe(sqlite)、compare_context_policies(sqlite)、live_probe(sqlite)、resident(ureq)、browser(browser-host)、av_decision(browser-host)。整个 examples 桶 43 文件 / 15,439 行。
- **浏览器/桌面/文档**：browser/ 15 文件 7,326 行（含 5 个 `*.test.mjs` 与 HTML/JSON）；desktop/ 3 文件 655 行；docs/ 54 文件 1,920,164 字节 / 11,929 行（51 个文本文件，另 3 个图片等二进制）。

### Top 30 源码文件（`kernel/src`，按非测试行降序，含类别）

| # | 文件 | 类别 | 原始行 | 内联测试估算 | 非测试行 | 字节 |
|---:|---|---|---:|---:|---:|---:|
| 1 | `kernel/src/host/mod.rs` | library-module | 8,663 | 282 | 8,381 | 395,003 |
| 2 | `kernel/src/host/testing.rs` | library-module | 5,457 | 0 | 5,457 | 214,078 |
| 3 | `kernel/src/history.rs` | library-module | 4,970 | 223 | 4,747 | 201,051 |
| 4 | `kernel/src/host/macro_host.rs` | library-module | 4,016 | 41 | 3,975 | 163,357 |
| 5 | `kernel/src/host/preroll.rs` | library-module | 4,426 | 530 | 3,896 | 179,803 |
| 6 | `kernel/src/triggers.rs` | library-module | 3,857 | 0 | 3,857 | 153,577 |
| 7 | `kernel/src/bin/hr-host.rs` | bin-target | 3,848 | 336 | 3,512 | 185,931 |
| 8 | `kernel/src/host/config.rs` | library-module | 4,447 | 946 | 3,501 | 215,605 |
| 9 | `kernel/src/harness.rs` | library-module | 3,361 | 0 | 3,361 | 141,726 |
| 10 | `kernel/src/managed.rs` | library-module | 3,141 | 0 | 3,141 | 109,751 |
| 11 | `kernel/src/host/assembly.rs` | library-module | 3,625 | 544 | 3,081 | 172,459 |
| 12 | `kernel/src/host/program.rs` | library-module | 3,059 | 0 | 3,059 | 127,105 |
| 13 | `kernel/src/host/llm.rs` | library-module | 3,013 | 0 | 3,013 | 132,970 |
| 14 | `kernel/src/request_cache.rs` | library-module | 2,783 | 0 | 2,783 | 94,617 |
| 15 | `kernel/src/archive_host.rs` | library-module | 2,705 | 73 | 2,632 | 116,396 |
| 16 | `kernel/src/host/device_bridge.rs` | library-module | 2,583 | 0 | 2,583 | 100,444 |
| 17 | `kernel/src/media/encode.rs` | library-module | 2,383 | 51 | 2,332 | 92,481 |
| 18 | `kernel/src/prompt.rs` | library-module | 2,589 | 270 | 2,319 | 112,625 |
| 19 | `kernel/src/host/parser.rs` | library-module | 2,356 | 49 | 2,307 | 86,219 |
| 20 | `kernel/src/tools.rs` | library-module | 1,944 | 0 | 1,944 | 70,036 |
| 21 | `kernel/src/targets.rs` | library-module | 2,848 | 926 | 1,922 | 113,705 |
| 22 | `kernel/src/contract/manage.rs` | library-module | 1,763 | 0 | 1,763 | 66,955 |
| 23 | `kernel/src/obs/report.rs` | library-module | 1,610 | 0 | 1,610 | 62,649 |
| 24 | `kernel/src/isolation.rs` | library-module | 1,544 | 0 | 1,544 | 57,649 |
| 25 | `kernel/src/macros/run.rs` | library-module | 1,548 | 69 | 1,479 | 55,626 |
| 26 | `kernel/src/contract/validate.rs` | library-module | 1,479 | 16 | 1,463 | 53,778 |
| 27 | `kernel/src/host/intents.rs` | library-module | 1,760 | 313 | 1,447 | 69,296 |
| 28 | `kernel/src/obs/projection.rs` | library-module | 1,439 | 0 | 1,439 | 50,599 |
| 29 | `kernel/src/media/timeline.rs` | library-module | 1,406 | 0 | 1,406 | 52,812 |
| 30 | `kernel/src/native.rs` | library-module | 1,464 | 71 | 1,393 | 53,527 |

### Top 30 集成测试文件（`kernel/tests` 顶层目标，按原始行降序）

| # | 文件 | 行数 | 字节 |
|---:|---|---:|---:|
| 1 | `kernel/tests/host_llm.rs` | 9,250 | 379,699 |
| 2 | `kernel/tests/w6_context.rs` | 7,344 | 345,869 |
| 3 | `kernel/tests/verify_video.rs` | 5,812 | 254,720 |
| 4 | `kernel/tests/host_program.rs` | 4,788 | 196,120 |
| 5 | `kernel/tests/macro_deps.rs` | 3,817 | 199,237 |
| 6 | `kernel/tests/change_watch.rs` | 3,692 | 187,457 |
| 7 | `kernel/tests/host_tools.rs` | 3,627 | 141,022 |
| 8 | `kernel/tests/verify_stream.rs` | 3,542 | 128,819 |
| 9 | `kernel/tests/direct_macro.rs` | 3,469 | 182,429 |
| 10 | `kernel/tests/w3_stream.rs` | 3,446 | 159,484 |
| 11 | `kernel/tests/trigger_wiring.rs` | 3,329 | 137,561 |
| 12 | `kernel/tests/verify_resident.rs` | 3,275 | 118,546 |
| 13 | `kernel/tests/transport.rs` | 3,255 | 118,802 |
| 14 | `kernel/tests/w5_input.rs` | 3,198 | 148,494 |
| 15 | `kernel/tests/macro_steps.rs` | 3,158 | 92,397 |
| 16 | `kernel/tests/harness_contract.rs` | 3,061 | 118,665 |
| 17 | `kernel/tests/host_preroll.rs` | 2,899 | 117,238 |
| 18 | `kernel/tests/contract_delta.rs` | 2,758 | 97,115 |
| 19 | `kernel/tests/macros.rs` | 2,744 | 94,899 |
| 20 | `kernel/tests/host_process.rs` | 2,673 | 118,950 |
| 21 | `kernel/tests/host_parser.rs` | 2,479 | 91,445 |
| 22 | `kernel/tests/ring_autonomy.rs` | 2,407 | 124,554 |
| 23 | `kernel/tests/w0_process.rs` | 2,399 | 89,803 |
| 24 | `kernel/tests/candidate_source.rs` | 2,362 | 120,603 |
| 25 | `kernel/tests/managed_lifecycle.rs` | 2,339 | 84,683 |
| 26 | `kernel/tests/voice_control.rs` | 2,210 | 112,131 |
| 27 | `kernel/tests/media_encode.rs` | 2,204 | 85,078 |
| 28 | `kernel/tests/kernel_contract.rs` | 2,124 | 84,089 |
| 29 | `kernel/tests/anchor_nodes.rs` | 2,077 | 78,671 |
| 30 | `kernel/tests/correction_w2.rs` | 2,042 | 85,225 |

### 其他类别中最大的文件（示例/浏览器/桌面/文档，各取前列）

| 桶 | 文件 | 字节 | 行数 |
|---|---:|---:|---:|
| kernel/examples | `kernel/examples/bench_gperf.rs` | 199,939 | 5,011 |
| kernel/examples | `kernel/examples/composable_harness.rs` | 33,580 | 867 |
| kernel/examples | `kernel/examples/evaluate_program_routes.rs` | 31,026 | 856 |
| kernel/examples | `kernel/examples/bench_tracking.rs` | 18,473 | 555 |
| kernel/examples | `kernel/examples/w45_wall_clock.rs` | 22,335 | 518 |
| kernel/examples | `kernel/examples/bench_targets.rs` | 18,357 | 499 |
| kernel/examples | `kernel/examples/av_decision/main.rs` | 16,163 | 494 |
| kernel/examples | `kernel/examples/bench_program_input.rs` | 17,662 | 451 |
| kernel/examples | `kernel/examples/bench_assembly.rs` | 12,798 | 375 |
| kernel/examples | `kernel/examples/bench_pool.rs` | 12,286 | 366 |
| kernel/examples | `kernel/examples/desktop_window.rs` | 13,713 | 364 |
| kernel/examples | `kernel/examples/duplex_intent/main.rs` | 12,398 | 341 |
| kernel/examples | `kernel/examples/bench_drain.rs` | 11,496 | 317 |
| kernel/examples | `kernel/examples/bench_wait.rs` | 10,383 | 315 |
| kernel/examples | `kernel/examples/bench_ready.rs` | 10,975 | 312 |
| browser/ | `browser/adapter.mjs` | 71,466 | 1,995 |
| browser/ | `browser/adapter.test.mjs` | 82,534 | 1,915 |
| browser/ | `browser/panel.html` | 54,406 | 1,895 |
| browser/ | `browser/adapter-scene.test.mjs` | 31,864 | 731 |
| browser/ | `browser/adapter-fixture.html` | 9,758 | 312 |
| desktop/ | `desktop/adapter.test.mjs` | 13,843 | 288 |
| desktop/ | `desktop/adapter.mjs` | 10,376 | 252 |
| desktop/ | `desktop/README.md` | 6,379 | 115 |
| docs/ | `docs/ENCODINGS.md` | 47,334 | 741 |
| docs/ | `docs/ARCHIVE-HOST.md` | 113,622 | 663 |
| docs/ | `docs/CONFIG.md` | 71,265 | 573 |
| docs/ | `docs/HOST.md` | 137,939 | 556 |
| docs/ | `docs/MANAGED.md` | 60,562 | 493 |

要点：最大生产文件为 `host/mod.rs`（原始 8,663 / 非测试 8,381 行）、`host/testing.rs`（5,457 行，纯非测试）、`history.rs`（4,970 / 4,747）、`host/config.rs`（4,447 / 3,501，内联测试 946）、`host/preroll.rs`（4,426 / 3,896）、`host/macro_host.rs`（4,016 / 3,975）、`triggers.rs`（3,857）、`bin/hr-host.rs`（3,848 / 3,512）、`host/assembly.rs`（3,625 / 3,081）、`harness.rs`（3,361）、`managed.rs`（3,141）。`host` 模块 33 个文件 55,880 行，是最重的单模块。

## 4. 公开 API 与边界初判

### lib.rs 导出

- `pub mod` 45 个（上方模块表），`pub use` **0** 条；根作用域 `pub` 类型/枚举共 7 个：`Ring`（lib.rs:53，enum）、`Handle`（:70，struct）、`Turn`（:84，struct，`#[must_use]`）、`Rights`（:255，struct）、`Decision`（:454，enum）、`Outcome`（:459，enum）、`Kernel`（:474，struct）。
- 模块文件内公开项合计（不含 lib.rs 根与 bin）：`pub fn` **2,445**、`pub struct` **693**、`pub enum` **298**、`pub const` **223**、`pub mod` **75**、`pub use` **60**、`pub trait` **22**、`pub type` **18**、`pub static` **2**；另有 `pub(crate)` 523 处。公开面最大的是 `host`（pub fn 706 / struct 162 / enum 49）与 `contract`（165 / 56 / 32），随后 media、macros、obs、transport。`#[doc(hidden)]` 在源码中存在（用于隐藏部分实现项），但公开项总量仍主要由 `pub mod` + 文档约定约束，而非可见性边界。

### 主要公开类型/入口（按脚本定位）

| 类型（限定路径） | 定义位置 | 门控 | pub fn（impl 内） | 文档摘要 |
|---|---|---|---:|---|
| `lib::Ring` (enum) | `kernel/src/lib.rs:53` | — | — | Management ceiling, independent of model effort, latency and routing. |
| `lib::Handle` (struct) | `kernel/src/lib.rs:70` | — | 1 |  |
| `lib::Turn` (struct) | `kernel/src/lib.rs:84` | — | 11 |  |
| `lib::Rights` (struct) | `kernel/src/lib.rs:255` | — | 3 |  |
| `lib::Decision` (enum) | `kernel/src/lib.rs:454` | — | — |  |
| `lib::Outcome` (enum) | `kernel/src/lib.rs:459` | — | — |  |
| `lib::Kernel` (struct) | `kernel/src/lib.rs:474` | — | 15 |  |
| `host::Host` (struct) | `kernel/src/host/mod.rs:931` | — | 104 |  |
| `host::HostConfig` (struct) | `kernel/src/host/config.rs:64` | — | 9 | The whole host configuration. |
| `host::Clock` (trait) | `kernel/src/host/mod.rs:150` | — | — | Monotonic microseconds for `Host::run`. `step` takes its entry time as an argument (ARCHITECTUR |
| `host::ManualClock` (struct) | `kernel/src/host/mod.rs:181` | — | 4 | A clock a test advances by hand. |
| `harness::Harness` (struct) | `kernel/src/harness.rs:897` | — | 30 |  |
| `adapter::Device` (trait) | `kernel/src/adapter/mod.rs:35` | — | — | A device the host can drive without ever blocking on it.  All methods return immediately and ar |
| `transport::ModelTransport` (trait) | `kernel/src/transport/mod.rs:173` | — | — | The seam between the host and model I/O. `stream_into` returns immediately; the blocking work h |
| `transport::ModelRequest` (struct) | `kernel/src/transport/mod.rs:62` | — | 2 | One model request. The transport is streaming only, so `stream` must be `true`; the field exist |
| `transport::TransportEvent` (enum) | `kernel/src/transport/mod.rs:111` | — | — | What the transport delivers to the host, one Responses event at a time.  A stream ends with exa |
| `contract::TriggerConfig` (struct) | `kernel/src/contract/config.rs:238` | — | 6 | The whole editable configuration of one Trigger instance. |
| `contract::TriggerState` (struct) | `kernel/src/contract/state.rs:80` | — | 13 | The observable state. Fields are private so that nothing edits them in place. |
| `contract::manage::Host` (trait) | `kernel/src/contract/manage.rs:56` | — | — | What the reducer needs from the host besides the Ring directory. |
| `obs::Projection` (struct) | `kernel/src/obs/projection.rs:402` | — | 12 | Folded view of an event stream. |
| `obs::ObsEvent` (struct) | `kernel/src/obs/event.rs:257` | — | 5 | One observation. `seq` is assigned by the bus; `at_us` is the monotonic microsecond clock value |
| `triggers::Trigger` (struct) | `kernel/src/triggers.rs:55` | — | 0 |  |
| `inference::Profile` (struct) | `kernel/src/inference.rs:29` | — | 2 |  |

### 稳定 / 实验 / 内部边界初判（基于门控、文档与调用证据；待架构负责人确认）

- **主契约/稳定候选**：`lib::Kernel`、`Ring`、`Handle`、`Turn`、`Rights`、`Decision`、`Outcome`；`host::Host`、`host::HostConfig`、`host::Clock`/`ManualClock`；`harness::Harness`；`contract::TriggerConfig`/`TriggerState`；`adapter::Device`；`transport::ModelTransport`/`ModelRequest`/`TransportEvent`；`obs::ObsEvent`/`Projection`。证据：都有专门文档（docs/HOST.md 556 行、docs/CONTRACT.md 325 行且由 contract_doc 生成校验、docs/ADAPTER-PROTOCOL.md、docs/TRANSPORT.md、docs/OBSERVABILITY.md、docs/KERNEL.md），并被 npm test/CI 直接执行的大目标（kernel_contract、host_llm、transport、contract_delta、contract_registry、contract_doc、contract_tg、ring_autonomy）覆盖；配置类型带 serde `deny_unknown_fields`。这些类型的方法数也最多（Host 104 个 pub fn、Harness 30、Turn 11、TriggerState 13、Projection 12、Kernel 15）。
- **受控启用/实验候选**：`operator`（lib.rs 注释明确 'Explicitly enabled, host-local AnyMatching operator control plane'，模块文档 'Trusted, explicitly enabled local AnyMatching operator control plane'，8 个 pub fn）；`executor`（模块文档 'Experimental Ring 2 selector'，3 个 pub fn）；`browser`（仅 feature=browser-host）、`history`/`sql_source`（仅 feature=sqlite）、`resident`（仅 feature=ureq）、`isolation`/`managed`（仅 cfg(windows)，涉及 Windows 隔离/部署）、`native`（受信程序后台构建，与 isolation 双向）；`managed` 与 `isolation` 合计 8,684 行且 gate 在平台。`voice` 标注为本地受信 voice indications（P03/G-08）。这些模块即使标为实验也全部是 `pub mod`；建议在边界文档中显式加 feature/平台说明与稳定级别。
- **内部实现但被 pub 暴露**：`testing`（模块文档 'Test facilities shared by integration tests'，4 个 pub fn）、`host/testing.rs`（5,457 行，host 模块的测试/模拟设施）、以及 45 个 `pub mod` 下的 2,445 个 pub fn 中大量只供 crate 内调用的项（对照 523 个 pub(crate) 可见当前靠可见性无法区分边界）。`bin/hr-host.rs` 的 3 个 `#[path]` 辅助模块不属于库 API。仓库未发现独立的 semver/API 稳定性规范文件；本初判仅作为第二阶段切分边界的输入，不构成对外兼容承诺。

## 5. Feature 组合矩阵与实跑结果

统一环境：Windows 11 ARM64 本机，使用独立的 `CARGO_TARGET_DIR`（空目录起测，最终大小见第 7 节），`--locked --offline`，`--manifest-path kernel/Cargo.toml`，cargo/rustc 1.99.0。矩阵在 clean 全量 check 之后顺序共用同一 target dir（首次构建已缓存依赖）；clean 行单独从空 target dir 开始。表中耗时为 PowerShell Stopwatch 包住整个 cargo 命令的墙钟毫秒（含 Cargo 启动/日志开销；四舍五入）。

| 组合 | 目标/命令要点 | 退出码 | 墙钟(ms) | 结果与归因 |
|---|---|---:|---:|---|
| default（all-targets） | `cargo check --locked --offline --manifest-path kernel/Cargo.toml --all-targets` | 0 | 379 | 通过；与 all-features 启用相同依赖集，复用已热产物 |
| --all-features --all-targets（clean） | 同左加 `--all-features --all-targets`，空 target dir | 0 | 64,187 | **通过**（1m03s，Cargo 结束时显示 1m 03s）；日志 104 行 `warning:`、0 行 `error` |
| --no-default-features --lib | `cargo check --locked --offline --no-default-features --manifest-path kernel/Cargo.toml --lib` | 0 | 18,690 | 通过（lib 编译成功，25 条 lib warning） |
| --no-default-features --all-targets | 同左加 `--all-targets` | 101 | 26,402 | **失败**：测试目标 `recovery_scripted` 3 处 `E0599`（`Host` 无 `archive` 方法，sqlite 被门控）；非库/非 bin 的既有测试假设问题 |
| 仅 sqlite：--no-default-features --features sqlite --all-targets | 同左 | 101 | 39,353 | **失败**：测试目标 `w5_input` 6 处 unresolved import `base64`（browser-host 才启用 base64 编解码依赖）；lib/bin 本身未见失败 |
| 仅 browser-host：--no-default-features --features browser-host --all-targets | 同左 | 0 | 48,776 | 通过（browser-host 隐含 sqlite，并启用 base64/png/jpeg/zune-jpeg） |
| 仅 ureq：--no-default-features --features ureq --all-targets | 同左 | 101 | 30,023 | **失败**：测试目标 `recovery_macro_workflow` 135 个错误（unresolved import `hyperreactor_kernel::history`、`archive_host`、找不到 `rusqlite`）；测试假设 sqlite 开启 |

结论与支持边界：**受支持并通过本机实跑**的是默认/all-features（等价依赖集）与仅 browser-host 的 all-targets、以及 no-default 的 `--lib`。**已知失败**是 no-default all-targets、仅 sqlite all-targets、仅 ureq all-targets——失败点都在集成测试目标（库/宿主主体可编），属于既有 feature 矩阵未被 CI 覆盖的结构性缺口，不应算作本次基线新引入的回归。文档本身存在矛盾：`docs/CONFIG.md:3` 写“嵌入式使用可通过 `cargo build --no-default-features` 构建精简内核和宿主……需要归档但不需要浏览器时可追加 `--features sqlite`”，而 `docs/TESTING.md:103` 写“feature-minimal host is outside the supported alpha configuration”。建议第二阶段统一支持矩阵并给 CI 增加对应 job；在结论中不要宣称“所有 feature 组合受支持”。

## 6. CI 平台、覆盖范围与验证盲区

`.github/workflows/ci.yml` 只有 1 个 job：`core`，`runs-on: windows-latest`（仅 Windows），`timeout-minutes: 35`，触发 push(main)/pull_request/workflow_dispatch，concurrency cancel-in-progress，permissions contents: read，actions 钉 SHA（checkout v7.0.1、setup-node v7.2.0，node 24）。步骤与命令（原文要点）：

1. `npm ci --ignore-scripts --no-audit --no-fund`
2. `rustc -vV`（只报告版本，**无 toolchain 锁定文件**；CI 用 runner 默认 stable）
3. `cargo run --locked --manifest-path kernel/Cargo.toml --example tg_demo`
4. `cargo check --locked --all-features --all-targets --manifest-path kernel/Cargo.toml`
5. `cargo test --locked --manifest-path kernel/Cargo.toml --test contract_doc --test contract_tg --test ring_autonomy --test regress_emission_time`
6. `npm test`
7. `git diff --exit-code`

`npm test` = `npm run test:host && test:infra && test:operator && test:recovery && test:desktop`（脚本静态解析）：

- `test:host`：`cargo test --all-features --lib` + 14 个 `--test`（kernel_contract, host_llm, encoder_thread_counts, direct_macro, host_loop, host_program, local_specialist, fix_concurrent_model_rounds_r2, host_recovery, recovery_process, program_pending_recovery, w3_stream, w5_input, transport）。
- `test:infra`：15 个 `--test`（host_tools, anymatching, candidate_source, capture_feed_blocks, change_watch, protocol_rebind, boost_ttl, contract_delta, contract_registry, harness_contract, trigger_wiring, admission, host_recovery, correction_w2, tracking_continuous）+ 6 个 `--example`（composable_harness, evaluate_program_routes, compare_context_policies, av_decision, motion_sensor, duplex_intent）。
- `test:operator`：any_operator_control；`test:recovery`：any_ledger_recovery；`test:desktop`：`node --test desktop/adapter.test.mjs` + `cargo run --example scoped_desktop`。
- 存在但**不在 npm test 链内**的脚本：`test:resident`、`test:browser`（release + acceptance_strict `--ignored`）、`test:ring2`（browser 子集）。

覆盖率（可复算，见脚本 `tests_and_cfg`）：kernel/tests 顶层集成测试目标 **168** 个，`npm test` 直接引用其中 **30** 个（17.9%）；加 CI 单独执行的 4 个（contract_doc, contract_tg, ring_autonomy, regress_emission_time）后并集 **34/168（20.2%）**，仍有 **134（79.8%）** 个集成测试目标从未在 CI 中执行。CI 的 `cargo check --all-features --all-targets` 会编译全部 168 个测试目标与 32 个 example（compile-only，不等于运行）。示例被执行 7 个（npm test 6 个 infra + scoped_desktop）加 CI 的 tg_demo = 8 个；`--lib` 内联测试由 test:host 执行。测试属性总计 `#[test]`/`#[tokio::test]` 3,062 个（kernel/tests，含辅助文件）与 402 个（src 内联）。

已知排除/未运行或未覆盖：

- **忽略测试**：kernel/tests 中经去注释/字符串后的 `#[ignore]` 共 **45** 处：`host_process.rs` 14、`isolation_untrusted.rs` 14、`fixtures/chrome_wave2.rs` 10、`fixtures/chrome.rs` 5、`programs.rs` 1、`w6_context.rs` 1；另 src 中 `host/assembly.rs` 1 处 Phase12 microbench。脚本不再把 `//!` 文档注释中的字面 `#[ignore]` 当成属性。Chrome 相关理由为需要已安装 Chrome/Chromium 与 npm 依赖；CI 的 npm test 不传 `--ignored`，test:browser/ring2 也不在 CI 链中。
- **浏览器测试**：browser/ 下 5 个 JS 测试文件（adapter-capture.test.mjs、adapter-scene.test.mjs、adapter-viewport.test.mjs、adapter.test.mjs、panel.test.mjs）未被 package.json 的任何脚本调用，npm test/CI 只跑 desktop/adapter.test.mjs；真实 Chrome 测试处于 ignore 且需 release+Chromium。
- **平台**：CI 仅 windows-latest。kernel/tests 中 0 个 `#[cfg(unix)]`，11 个顶层测试目标含 102 处 cfg(windows) 属性；src 中仅 `bin/hr-host.rs:843` 1 处 `#[cfg(unix)]`，另有 11 个 src 文件含 cfg(windows)。没有 Linux/macOS 构建或测试 job；Linux/Debian x86-64 行为未被验证（见第 7 节待提供项）。
- **feature 矩阵**：CI 只检查 `--all-features`（与 default 等价的依赖集），不跑 `--no-default-features`、sqlite-only、browser-host-only、ureq-only；本机实测显示其中 3 个 all-targets 组合失败（第 5 节）。
- **工具链与质量门禁**：无 clippy、rustfmt、rustdoc 构建、覆盖率阈值、benchmark 回归门槛；无 `-D warnings`（本机 clean all-features check 有 104 行 warning 仍成功）。`npm test` 中 host_recovery 在 test:host 与 test:infra 重复运行。
- **未执行项（本次）**：npm test 未在本工作树执行（无 node_modules，未做 npm ci）；未跑真实 Chrome/ignored 测试；未跑完整 `cargo test --no-run --all-targets`（时间/磁盘预算内只跑了选取的 5 个目标，见第 7 节）；未测 Windows x86-64；未测 Linux。

## 7. 构建性能基线（Windows 本机实测）

### 环境（实测）

- OS：Microsoft Windows 11 专业版，Version 10.0.26300，**ARM64**（本机不是 x86-64；因此以下数字标注为 Windows 11 ARM64）。
- CPU：Qualcomm Snapdragon X Elite X1E78100，12 核 / 12 逻辑处理器，标称 3,417 MHz。
- 内存：总 33,102,576 KB（约 31.6 GiB），采样时空闲 12,934,532 KB（约 12.3 GiB）。
- 磁盘：测量卷采样时空闲 157,084,155,904 字节（约 146.3 GiB；其他并行工作树会释放/占用，观察期间空闲量有波动）；系统卷空闲约 82.6 GB。本基线专用 target dir 最终大小 **5,080.2 MiB（5,327,690,201 字节）**；结束时测量卷空闲 176,769,703,936 字节（约 164.6 GiB，受其他进程影响，非本任务独占）。
- 工具链：cargo 1.99.0（5f94df478 2026-08-27）、rustc 1.99.0（b940084d7 2026-09-28，host `aarch64-pc-windows-gnullvm`，LLVM 23.1.3）、git 2.56.0.windows.1、node v24.20.0、npm 11.19.0、Python 3.13.15。Cargo 缓存为预置共享缓存（非随仓库提交）。
- 依赖获取：measure 前执行 `cargo fetch --locked --manifest-path kernel/Cargo.toml`（4,043 ms，网络下载了本地缓存缺失的 crate，包括 macOS-only 的 core-foundation 0.10.1 等）；在此之前 `cargo metadata --locked --offline` 因缺 `core-foundation v0.10.1` 失败。之后所有测量命令均为 `--locked --offline`。这提示新环境需要先完整 fetch（或携带 vendored/共享缓存），仅 Windows 依赖缓存不足以跑 `--offline` metadata。

### 实测命令与结果（顺序执行，单 target dir，无并行 Cargo）

| 项目 | 命令 | 退出码 | 墙钟(ms) | 备注 |
|---|---|---:|---:|---|
| clean check | `cargo check --locked --offline --all-features --all-targets --manifest-path kernel/Cargo.toml`，空 target dir | 0 | **64,187** | 22:20:28–22:21:32 +08:00；Cargo 报告 1m 03s |
| incremental check | touch `kernel/src/lib.rs` mtime 后重跑同一命令（内容不变，git 保持干净） | 0 | **12,230** | 22:22:20–22:22:32；Cargo 报告 11.97s |
| no-op check | 不改文件再跑同一命令 | 0 | **610** | Cargo 报告 0.24s；Cargo 启动与依赖图检查开销 |
| selected `cargo test --no-run` | `cargo test --locked --offline --all-features --no-run --lib --test kernel_contract --test contract_doc --test regress_emission_time --test ring_autonomy --manifest-path kernel/Cargo.toml` | 0 | **91,887** | 1m31s；生成 5 个可执行（lib + 4 test） |
| focused test 1 | `cargo test --locked --offline --all-features --test regress_emission_time --manifest-path kernel/Cargo.toml -- --test-threads=2` | 0 | **2,549** | 2 passed, 0 failed（用例内部 0.01s） |
| focused test 2 | `cargo test --locked --offline --all-features --test contract_doc --manifest-path kernel/Cargo.toml -- --test-threads=2` | 0 | **1,573** | 4 passed, 0 failed（用例内部 0.02s） |

未测：完整 `cargo test --no-run --all-targets`（168 个集成目标；check 已产生 5.0 GiB target，为控制时长/磁盘未做全量链接）；release 构建；npm test。以上数据均为单次样本（非统计分布），不含缓存冷启动以外的方差分析。

### Linux / Debian x86-64：**待 Astra 提供**

| 项目 | 状态 |
|---|---|
| OS/内核、CPU 型号与核数、内存、磁盘空闲、rustc/cargo/LLVM/git 版本 | 待 Astra 提供 |
| clean `cargo check --locked --offline --all-features --all-targets`（空独立 target dir）耗时 | 待 Astra 提供 |
| incremental（touch lib.rs）耗时、no-op 耗时 | 待 Astra 提供 |
| 代表性 feature check（no-default lib / browser-host / sqlite / ureq）结果与耗时 | 待 Astra 提供 |
| 聚焦测试耗时（regress_emission_time、contract_doc）与结果 | 待 Astra 提供 |
| 备注：npm ci 与 playwright-core 在 Linux 是否可用、CPU/磁盘限制 | 待 Astra 提供 |

请求模板（请 Astra 在 Debian x86-64 上按此填写，勿估填）：

    环境：uname -a=___; lscpu 型号/核数=___; free -h 总/可用=___; df -h 目标卷可用=___; rustc -vV=___; cargo -V=___; git --version=___
    准备：git fetch origin && git checkout 42158a9acd06fde15db050d1594824922a991d4d；cargo fetch --locked --manifest-path kernel/Cargo.toml
    目标目录：独立 CARGO_TARGET_DIR（记录路径与最终大小）
    1) clean：rm -rf $CARGO_TARGET_DIR；/usr/bin/time -v cargo check --locked --offline --all-features --all-targets --manifest-path kernel/Cargo.toml
    2) incremental：touch kernel/src/lib.rs；重复 1) 的 check 命令；再跑一次不改文件的 no-op
    3) feature：分别跑 --no-default-features --lib、--no-default-features --features browser-host --all-targets、--no-default-features --features sqlite --all-targets、--no-default-features --features ureq --all-targets，记录退出码/首错/耗时
    4) 测试：cargo test --locked --offline --all-features --no-run --lib --test kernel_contract --test contract_doc --test regress_emission_time --test ring_autonomy；再跑 --test regress_emission_time 与 --test contract_doc（记录 passed/failed 与耗时）
    回报格式：每行 命令、退出码、墙钟秒、target 大小、告警/错误摘要、环境字段

## 8. 主要风险 / 技术债摘要（分级输入）

### 高

1. **单 crate 巨石 + 强连通依赖**：45 个模块中 23 个同属一个 SCC，另有 `{isolation, native}` 小环；21 对双向边，`host` 与 prompt/inference/media/tools/managed/targets/signals/stream_drain 等双向。顶层模块不能独立演进/编译，修改常跨模块联动（本轮 46 个开放 PR 大量占用 host/mod、host/config、host/llm、host/assembly、host/testing、history、triggers 等文件即为例证），是第二阶段切分边界的首要对象。
2. **超大文件**：`host/mod.rs` 8,663 行（非测试 8,381）、`host/testing.rs` 5,457、`history.rs` 4,970、`host/config.rs` 4,447、`host/preroll.rs` 4,426、`host/macro_host.rs` 4,016、`triggers.rs` 3,857、`bin/hr-host.rs` 3,848、`host/assembly.rs` 3,625、`harness.rs` 3,361、`managed.rs` 3,141；Top 30 文件合计非测试行 85,347 行（占 src 非测试 147,077 的 58.0%）。单文件规模推高编译/审查/合并冲突成本，也降低可独立测试性。
3. **验证盲区大**：CI 只执行 34/168 个集成测试目标（20.2%），134 个目标在 CI 中只编译不运行（含 acceptance_strict/wave2、host_preroll、verify_video、w6_context、active_vision 等大目标）；45 个忽略测试（真实 Chrome/隔离 untrusted 等）与 5 个浏览器 JS 测试不在 npm test/CI；仅 Windows 平台（Linux 完全无 job，待 Astra 数据）；feature 组合矩阵只过 all-features；无 clippy/fmt/覆盖率门槛。
4. **feature/平台门控与文档矛盾**：src 493 个 cfg 属性行（sqlite 268、browser-host 28、ureq 6、windows 91、test 107），tests 217 个（windows 102、sqlite 74、browser-host 39、ureq 1）；`managed`/`isolation` 仅 Windows。本机实测 no-default all-targets、sqlite-only all-targets、ureq-only all-targets 均因测试目标假设失败；同时 docs/CONFIG.md:3 宣称可用 `--no-default-features` 精简构建而 docs/TESTING.md:103 又将其排除在受支持 alpha 配置之外。这直接削弱“支持哪些组合”的可信度。
5. **公开面缺乏可见性边界**：45 个 `pub mod`、2,445 个 `pub fn`、693 个 `pub struct`、298 个 `pub enum`、22 个 `pub trait`，lib.rs 无 `pub use` 聚合入口，`pub(crate)` 523 处与 pub 项混排；没有独立 API 稳定性政策。JS 适配器、测试与外部使用者可依赖任意公开项，边界收敛前难以判断破坏性变更。

### 中

6. **特性/平台门控分散**：sqlite 门控在 host 200、harness 26、(root) 16、prompt 14、resident 10、budget 2 处，tests 74 处；browser-host 在 host 11、media 10、adapter 4、(root)/contract/history 各 1，tests 39；ureq 在 (root) 3、transport 3；Windows cfg 在 11 个 src 文件与 11 个测试目标。建议第二阶段集中 feature 定义与编译矩阵（CI 增列 no-default / sqlite / browser-host / ureq 的 lib/bin check，并修正测试的 feature 假设）。
7. **构建与复现成本**：clean all-features all-targets check 64.2s（ARM64，依赖已缓存），incremental 12.2s，target 5.0 GiB；完整测试链接未测但 selected 5 个目标已需 91.9s。新环境必须先 `cargo fetch` 全部平台依赖（含 macOS core-foundation）才能 `--offline` metadata；CI 无 toolchain 锁定（只 `rustc -vV`）；本地 rustc 1.99.0/ARM64 与 Linux x86-64 的构建性能/行为未验证。
8. **测试代码体积与重复**：kernel/tests 297 文件 226,401 行，3,062 个测试属性 + src 402 个；Top 测试文件 host_llm 9,250 行、w6_context 7,344、verify_video 5,812、host_program 4,788、macro_deps 3,817；95 个辅助 .rs 文件；`host_recovery` 在 npm test 中被重复执行。测试堆叠增加 CI 时限（35 min）与全量链接成本，也掩盖了未执行目标的真实覆盖。
9. **文档/生成契约漂移风险**：docs 54 文件 1.92 MB（ARCHIVE-HOST 113 KB、HOST 138 KB 等），docs/CONTRACT.md 由 contract_doc 测试生成校验；但 docs/ARCHITECTURE.md 自述为早期约定（含旧模块名），docs/CONFIG.md 与 docs/TESTING.md 的 feature 支持说法互相矛盾；本文件是新架构基线，若不随代码更新会形成第二套漂移源。

### 低（结构性观察）

10. **模块系统外的辅助文件**：`bin/hr-host.rs` 通过 `#[path]` 引入 3 个 CLI 模块（audio_request_cli/goals_cli/voice_query_cli，共 1,533 行），`managed.rs` 用 `include_str!` 嵌入 `managed_roi.rs`（11 行）；它们不在库模块图中，IDE/依赖审计/重构工具容易漏看。
