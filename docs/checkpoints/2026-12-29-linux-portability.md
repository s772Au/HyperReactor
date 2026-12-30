# 2026-12-29 · Linux 适配盘点与验证交接

[测试入口](../TESTING.md) · [路线图](../../ROADMAP.md) · [单命令验证脚本](../../scripts/verify-linux-portability.sh)

**证据等级。** 本报告先在 `main` `3ec81e0d` 上做只读盘点，再把五条已存在的 `origin/codex/linux-*` 分支合入本地 `dsh/linux-portability`，在 Windows 11 的 WSL2 Ubuntu 22.04.5 上做 Linux 用户态的编译和测试。它是 WSL2 实测，不是 Linux 真机、Debian 净室或 GitHub CI 的通过声明。所有实测均为本地合成输入，不使用账号、密钥或付费端点。

**2026-12-30 更新。** 本报告 §1–§7 保留对旧基线 `3ec81e0d` 的盘点；随后 `origin/main` 前进到 `4bea9c9d`，本分支已将其合入（merge commit `18cebd379d37a0040c012dff29c1631adff93afa`）。新基线计数、冲突解决与合并后验证见 §8。此后 lead 推送本分支被 GitHub 拒绝：当前 OAuth App token 没有 `workflow` scope，不能更新 `.github/workflows/ci.yml`。最终的最小重编把 live workflow 恢复为最新 `origin/main` 原样，Linux CI 改动仅作为 `scripts/linux-ci-draft.patch` 草案交付（§5、§9）；本分支不再声称 CI 已接线。

**2026-12-30 第二轮更新。** `origin/main` 已到 `3e8b2942` 并再次干净合入（merge commit `9af134417cc2d2d0e6363f832d235b7775b73387`，tree `6ac9fe48d6674ef9a31ea13c61486192497f42e8`）。WSL2 安装 Chrome for Testing 159.0.8154.112 后，此前 SKIPPED 的 Chromium 浏览器适配器、启动与 host-process 检查已实跑通过；验证脚本新增 libtest/TAP 结果计数守卫。详见 §10；§8、§9 中旧的未验证/基于旧树的措辞以 §10 为准。

**2026-12-30 第三次更新。** `origin/main` 又前进到 `40976cf2`（11 个提交），lead 已把其合入本分支为 merge commit `a640ebac`。唯一冲突在 `docs/TESTING.md`：保留 main 的新浏览器说明，再接上分支的 Linux 三段并移除旧 Google Chrome 句。已在 `a640ebac` 的 `git archive` 上重跑完整 WSL2 验证，并按 main 新增的 16 个测试更新 `npm test` 预期计数；结果见 §11。

**2026-12-30 第四次更新。** `origin/main` 再前进到 `31a81472`（10 个提交），本分支干净合入为 merge commit `66ecebfa`。WSL2 临时安装官方 Node v24.24.0，修复脚本的 Node24 spec-reporter 摘要解析并把 `npm test` 预期数改为 1364；Node24 下 verify `SCRIPT_EXIT=0`。此前未跑的 release `acceptance_strict`（`npm run test:resident`，12 passed / 15 ignored）、`acceptance_wave2`（7 passed）与 `HRT_TEST_CHANNEL=system-chromium npm run test:browser`（15 passed）全部实跑通过；详见 §12（§10/§11 的旧边界以 §12 为准）。

**2026-12-30 第五次更新。** `origin/main` 前进到 `664c5622`（#337 浏览器 channel 选择等 12 个提交），本分支合并为 `0fe6730e`，唯一冲突 `kernel/src/host/testing.rs` 手工解决（保留 main 的 `browser_channel`/`browser_note`/启动验证与分支的 `crate::adapter::local_file_url`；其余 26 个 main 改动文件均自动合并），随后 `2274fb6c` 只更新脚本预期数。Node24 下全套 verify `SCRIPT_EXIT=0`，45 行 **1423 passed / 0 failed / 1 ignored**，npm **1384**、desktop **12/12**、launch **2/2**、adapterlinux **60/60**、host-process **7/7**；release resident **13 passed /15 ignored**、acceptance_wave2 **7**、`test:browser` **15 passed**。详见 §13。

**2026-12-30 第六次更新。** `origin/main` 前进到 `b2f00383`（新增 av_decision 示例/研究资料等），本分支合并为 `0f6745b5`；唯一冲突 `docs/TESTING.md` 已保留 main 新 `av_decision` infra 描述 + 分支精确 resident 行（11 process scenarios + 2 offline checks = 13 active）。随后 `2825802a` 只更新验证脚本 npm 预期（34行/1384 → 35行/1469，逐 suite 核对 +85 全部来自 main 新测试/新 example；共46条结果行1508 passed/1 ignored）。Node24 下 verify `SCRIPT_EXIT=0`；release resident 13/15 ignored、wave2 7、browser 15 全过。详见 §14。

**2026-12-30 第七次更新。** `origin/main` 前进到 `38900760`（新增 motion_sensor/tracking_continuous、transport/w5/budget 等测试），本分支合并为 `b9664894`，唯一冲突 `docs/TESTING.md`：采用 main 新 motion_sensor infra 行 + 分支精确 resident 行。随后 `127680e5` 只刷新脚本预期（npm 35行/1469→37行/1517；逐 suite +48 = lib+2、recovery+12、transport+1、w5+7、av_decision+3、新 tracking_continuous 22、新 motion_sensor 1）。Node24 最终 verify SCRIPT_EXIT0：48 条结果 **1556 passed/0 failed/1 ignored**、npm37行1517、desktop12/12、launch2/2、adapterlinux60/60、host-process7/7；release resident 13/15 ignored、wave2 7、browser15 全过；详见 §15。

**2026-12-30 第八次更新。** `origin/main` 前进到 `dd5610d1`（duplex_intent 等），本分支合并为 `7128295d`。`docs/TESTING.md` 再冲突；为停止上游每次改动 infra/resident 表行引起的反复冲突，本次**采用上游完全相同的 test:infra 与 resident 行**（不再自定义 resident 精确 count；Linux 三段说明仍在下方且保留），随后 `75051402` 只刷新脚本预期（npm37行/1517→38行/1529；recovery+6、新duplex_intent main+6、新example行+1）。Node24 最终 verify SCRIPT_EXIT0：49条结果 **1568 passed/0 failed/1 ignored**、npm38行1529、desktop12/12、launch2/2、adapterlinux60/60、host-process7/7；resident 13/15 ignored、wave2 7、browser15 全过；详见 §16。

## 结论

- **没有找到这五条分支的 PR 或 CI 证据。** `gh api repos/s772Au/HyperReactor/pulls?state=all&head=s772Au:<branch>` 五条均返回 `[]`；每个 head 的 `commits/<sha>/check-runs` 与 `actions/runs?head_sha=<sha>` 的 `total_count` 均为 0，`gh run list --branch <branch>` 也为空。当时的 `Core checks` 只由 push `main`、`pull_request` 和 `workflow_dispatch` 触发；只推分支不会产生运行。`main` `3ec81e0d` 自己的 push 运行成功（[run 52538518379](https://github.com/s772Au/HyperReactor/actions/runs/52538518379)），但它当时只有 `windows-latest`。

- **当前 main 在 Linux 上并非全绿。** WSL2 上 `cargo check --locked --all-features --all-targets` 先在 `managed_lifecycle` 报 `E0432`（unresolved import `hyperreactor_kernel::managed`）；单独 `cargo check --test contract_slots` 有 17 个 `E0599`（`bound_triggers`、`retarget_allowed`、`retarget_program` 只在 `#[cfg(windows)]` 的 `managed.rs` 中定义）。另外 `w7_program_frames` 的 `a_program_with_view_and_no_capture_feed_reads_the_whole_latest_frame` 失败（`VIEW reads the latest published frame`），`w0_process` 的 `w0_3f_exit_refuses_panel_port_and_leaves_no_host_or_adapter_process` 失败（`the host process is in the external snapshot`）。`change_watch` 两条改动用例在本地 main 上也通过，它们的改动是抗时序的加固，不是此处复现的失败。

- **77/102 与 `main` `3ec81e0d` 的 grep 行数一致，但严格计数是源码 77 行、测试 101 行 cfg 属性加 1 行文档注释。** 见下一节。

- **建议采用已有五条分支的组合，而不是重写。** 五条分别可干净 merge 到 main；按 core-support → local-page-urls → frame-probe → browser-fixtures → w0-process-checks 的顺序五次 merge 也全部干净（本地 merge commits `ed613270`、`075301c6`、`561d9fb3`、`6354a515`、`4c293127`）。本分支已包含这些合并，并新增本报告与单命令验证脚本；原计划的 Linux CI 改动因当前 token 无 `workflow` scope，只作为 `scripts/linux-ci-draft.patch` 草案交付，live `.github/workflows/ci.yml` 保持最新 `origin/main` 原样（§5、§9）。

- **合并后的 WSL2 结果：** `cargo check --all-features --all-targets` 通过；`npm test` 30 个测试结果行合计 1201 passed / 0 failed / 1 ignored；`contract_slots` 15/15、`w0_process` 8/8、`w7_program_frames` 3/3。**缺口：** 没有 `/usr/bin/chromium`，浏览器适配器与 7 个 Chromium host-process 检查没有运行；`acceptance_strict`、`acceptance_wave2` 与 release 的 resident 用例没有运行；Windows 回归没有运行；WSL2 的 Node 是 22.23.1 而不是文档要求的 24。

## 1 · 分支、PR 与 CI 记录

| 分支（`origin/codex/linux-…`） | head | merge-base | 领先 / 落后 main | 提交 | 文件 | 关联 PR | check-runs / workflow runs | 已并入 main？ |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `linux-core-support` | `a827105e` | `09fe66b5` | +1 / −5 | 1 | 7 | 无 | 0 / 0 | 否 |
| `linux-local-page-urls` | `2b8576cf` | `fb70c797` | +1 / −4 | 1 | 6 | 无 | 0 / 0 | 否 |
| `linux-frame-probe` | `a9c9bd29` | `fb70c797` | +1 / −4 | 1 | 1 | 无 | 0 / 0 | 否 |
| `linux-browser-fixtures` | `dca523e0` | `fb70c797` | +4 / −4 | 4 | 10 | 无 | 0 / 0 | 否 |
| `linux-w0-process-checks` | `755f86ec` | `fb70c797` | +3 / −4 | 3 | 6 | 无 | 0 / 0 | 否 |

核对方法：`git ls-remote origin 'refs/heads/codex/linux-*'` 的五个 head 与本地 remote-tracking ref 一致；`git rev-list --count main..origin/<branch>` 得出领先数；`git merge-base main origin/<branch>` 得出 merge-base；`main` 为 `3ec81e0da23f1aa3dcde5cafa7da24ded7cc26be`。逐条 `git merge-tree --write-tree main origin/<branch>` 均 exit 0；另在临时隔离 clone 中按上述顺序实际 `git merge --no-ff` 五次，全部 exit 0。

PR 与 CI：GitHub API 的 pulls（state=all，按 head=`s772Au:<branch>`）、repository PR 列表、`commits/<head>/check-runs`、`actions/runs?head_sha=<head>` 均无记录。`.github/workflows/ci.yml` 原先的触发条件只包含 push `main`、`pull_request`、`workflow_dispatch`，因此“零运行”不代表测试通过 —— 这些分支没有任何 CI 结果可引用。

## 2 · `cfg(windows)` 实测统计（只统计 `main` `3ec81e0d`）

复核命令：

```sh
git grep -n -E 'cfg.*windows' 3ec81e0d -- kernel/src kernel/tests
```

**grep 行数：`kernel/src` = 77，`kernel/tests` = 102。** 与用户给的 77/102 相符。逐行拆分如下：

| 形式 | `kernel/src` 行数 | `kernel/tests` 行数 |
| --- | ---: | ---: |
| `#[cfg(windows)]` | 62 | 94 |
| `#[cfg(not(windows))]` | 12 | 6 |
| `#[cfg(all(test, windows…))]`（3 条：all(test,windows) ×2；all(test,windows,feature="browser-host") ×1） | 3 | 0 |
| 文件级内部属性 `#![cfg(windows)]`（`isolation_untrusted.rs:8`） | 0 | 1 |
| 文档注释中提及 `#[cfg(windows)]`（`managed_lifecycle.rs:4`） | 0 | 1 |
| **合计** | **77** | **102** |

因此精确的 cfg 属性行数是 **77 / 101**；tests 的第 102 行是文档注释。`kernel/src` 与 `kernel/tests` 中没有 `cfg!(windows)`、`cfg_attr(…windows…)`、`cfg(any(…windows…))` 或 `cfg(target_os = "windows")` 的其他写法（`cfg(target_os="linux"|"unix")` 也不存在）。

> 合入五条分支后，`kernel/src` 仍是 77 行；`kernel/tests` 变成 128 行（core-support 给 `managed_lifecycle.rs` 中原先无门控的 Windows-only helper/test 补了 `#[cfg(windows)]`，其他分支补了少量 `cfg(not(windows))`/`cfg(target_os="linux")`）。上面的 77/102 是 `main` 基线的口径。

### 2.1 `kernel/src`：按功能分类（77 行 / 12 文件）

| 类别 | 文件 · 行数 | 门控的具体内容 | 行号（main） |
| --- | --- | --- | --- |
| A · 隔离与受管 worker 的核心边界 | `lib.rs` 7 | `pub mod isolation`、`pub mod managed`（928/930）；`Slot.stop` 及 cancel 中的 stop 请求（329/405）；`Kernel.program_mappings` 字段与初始化（473/512）；`register` 重置 stop（584） | 329, 405, 473, 512, 584, 928, 930 |
| A · 隔离与受管 worker 的核心边界 | `native.rs` 14 | Windows Job Object 的 `compile_constrained` / `compile_confined`、`label_low_mandatory`、staging、`win` 模块与测试；`toolchain` 的 crt-static 参数、`plain_win32_path`；非 Windows：普通 rustc 参数、no-op `label_low_mandatory`（3 条 `not(windows)`） | 52, 67, 83, 110, 237, 296, 332, 361, 365, 371, 391, 495, 1241, 1346 |
| A · 隔离与受管 worker 的核心边界 | `wait.rs` 10 | Windows `WaitOnAddress` 原生等待后端与 native 状态；`not(windows)` 走 condvar 回退（198/294/339） | 164, 192, 198, 253, 294, 330, 335, 339, 349, 433 |
| A · 隔离与受管 worker 的核心边界 | `adapter/stdio.rs` 2 | `CREATE_NO_WINDOW` 常量与 `CommandExt::creation_flags` | 30, 668 |
| B · 受管 worker 的帧、信号与 ROI | `host/program.rs` 6 | `PublishedFrame.decoded`、`managed_pixels`、`ManagedRunner` 及 `ProgramRunner` impl、`cfg(all(test, windows, feature="browser-host"))` 单测 | 174, 241, 2388, 2393, 2415, 2543 |
| B · 受管 worker 的帧、信号与 ROI | `signals.rs` 8 | `FrameBody::Detached`、`pool_argument` / `detach_pool_argument`、`attach_managed_input`、`authorized_tile`、managed attach 单测 | 27, 36, 45, 139, 150, 340, 579, 954 |
| B · 受管 worker 的帧、信号与 ROI | `frames.rs` 9 | `program_roi` / `ProgramMappings`（4/6）、`Frame::from_parts`（155）、Windows `RemoteFrame`/共享内存 `Pixels`/`win` 模块（360–364, 616 测试）；`not(windows)`：堆上 `Pixels`（341/343） | 4, 6, 155, 341, 343, 360, 362, 364, 616 |
| B · 受管 worker 的帧、信号与 ROI | `roi.rs` 1 | `Roi::intersection`（tile 重组） | 73 |
| C · 浏览器受管 worker 与主机入口 | `browser.rs` 8 | `worker` 模块（7）、`Command::Program`（57）、`service` 字段（183）、lane service 构造（384）与命令处理（1018/1023）；`not(windows)` 对 Program lane 的拒绝（394） | 7, 57, 183, 384, 394, 459, 1018, 1023 |
| C · 浏览器受管 worker 与主机入口 | `bin/hr-host.rs` 8 | console 控制事件与安装（462, 2887）、`managed_host` 模块（1012）、`device_job`（1780, 1893）、Windows node basename 检查（2818）、managed 启动分支（2850）；`not(windows)` 的 fail-closed 拒绝（2863） | 462, 1012, 1780, 1893, 2818, 2850, 2863, 2887 |
| D · 平台探针与存活检测回退 | `host/testing.rs` 2 | `machine_load` 用 WMI 读整机负载（1965）；非 Windows 返回 `None`（1987） | 1965, 1987 |
| D · 平台探针与存活检测回退 | `checkpoint.rs` 2 | `process_alive` 的 Win32 实现（1158）；`not(windows)` 替代实现（1183） | 1158, 1183 |
| **合计** | **12 文件 · 77 行** | `#[cfg(windows)]` 62 + `not(windows)` 12 + `all(test,windows…)` 3 | |

归类口径：A=隔离、Job Object、Wait 后端和 Windows 专属控制台/进程标志（33 行：7+14+10+2）；B=受管 worker 的帧、信号、ROI 与内存映射（24 行：6+8+9+1）；C=浏览器 worker 与主机启动入口（16 行：8+8）；D=机器负载/进程存活这类已有非 Windows 回退的平台探针（4 行：2+2）。正门控 65 行（62+3），反向门控 12 行。

### 2.2 `kernel/tests`：按功能分类（102 行 / 11 文件）

| 类别 | 文件 · 行数 | 说明 | 行号（main） |
| --- | --- | --- | --- |
| E · Windows 受管 worker 生命周期与部署用例 | `managed_lifecycle.rs` 43 | Windows worker 生命周期/看门狗/配额等测试与 helper 全部 `#[cfg(windows)]`；Linux 只运行 `sha256_matches_known_vectors`（1 个测试） | 548, 568, 589, 623, 649, 720, 763, 801, 861, 900, 932, 963, 990, 1050, 1121, 1196, 1280, 1340, 1394, 1429, 1445, 1494, 1526, 1559, 1589, 1595, 1601, 1616, 1648, 1702, 1758, 1809, 1830, 1856, 1878, 1902, 1919, 1942, 1962, 1986, 2046, 2160, 2181 |
| E · Windows 受管 worker 生命周期与部署用例 | `host_program.rs` 6 | managed ROI / exclusive / relay 测试与 helper | 3666, 3672, 3678, 3684, 3690, 3708 |
| E · Windows 受管 worker 生命周期与部署用例 | `verify_resident.rs` 6 | managed worker 源码常量与 `managed_in_process` / `hr_host_process` 模块 | 1511, 1526, 1543, 1560, 1579, 2442 |
| E · Windows 受管 worker 生命周期与部署用例 | `programs.rs` 2 | 可信源码部署测试 | 92, 164 |
| F · Windows 进程快照、进程树与等待后端用例 | `host_process.rs` 26 | `#[cfg(windows)]` 24：PowerShell WMI 进程快照、`taskkill`、创建标志、7 个 managed 用例与 helper；`not(windows)` 2：空进程列表回退与 creation_flags 忽略 | 224, 241, 246, 351, 414, 419, 620, 1096, 1450, 1475, 1494, 1535, 1558, 1595, 1641, 1769, 1883, 2028, 2165, 2206, 2249, 2256, 2263, 2270, 2277, 2411 |
| F · Windows 进程快照、进程树与等待后端用例 | `wait.rs` 7 | WaitOnAddress 原生行为与句柄关闭用例；`not(windows)` 断言 Condvar 后端 | 35, 520, 539, 570, 595, 638, 662 |
| F · Windows 进程快照、进程树与等待后端用例 | `acceptance_strict.rs` 3 | `taskkill` 树杀（494）、PowerShell 进程快照（554）、`not(windows)` 空回退（553） | 494, 553, 554 |
| F · Windows 进程快照、进程树与等待后端用例 | `acceptance_wave2.rs` 1 | `kill_tree` 里的 `taskkill` | 351 |
| F · Windows 进程快照、进程树与等待后端用例 | `w0_process.rs` 5 | Windows PowerShell 进程表 / `processes` helper（3 条）；`not(windows)` 空回退（2 条） | 355, 428, 460, 1743, 1765 |
| G · 平台专属单测 | `obs.rs` 1 | Windows 文件锁下 JSONL 备份用例（`#[cfg(windows)]`） | 1053 |
| H · 整个测试 crate 的 Windows 限制 | `isolation_untrusted.rs` 1 | 文件级 `#![cfg(windows)]`，Windows 隔离语义的未受信执行用例在 Linux 完全不编译 | 8 |
| — · 文档注释提及 | `managed_lifecycle.rs` 1 | 不是属性：doc 里的 `#[cfg(windows)]` 字样 | 4 |
| **合计** | **11 文件 · 102 行** | 属性 101（94 `#[cfg(windows)]` + 6 `not(windows)` + 1 `#![cfg(windows)]`）+ 注释 1 | |

归类口径：E=受管 worker 生命周期/部署用例（57 行：43+6+6+2）；F=进程快照、进程树、等待后端与验收辅助（42 行：26+7+3+1+5）；G=平台专属文件锁单测（1）；H=整文件 Windows 限制（1）；另有 1 行文档注释。正门控（`#[cfg(windows)]` 94 + 文件级 1）95 行，反向门控 6 行。

### 2.3 分类读法（要点）

- **真正“Linux 上不提供、必须 fail-closed”的功能** 集中在 A/B/C：Windows 受管 worker 的 Job Object 隔离、共享内存帧映射、受管 worker 生命周期与 Windows 服务；Linux 的 `hr-host` 在 `programs.managed` 出现时仍打印 `managed programs need Windows` 并退出 `EXIT_CONFIG`（`hr-host.rs:2863` 的 `not(windows)` 分支），本分支没有放宽它。`isolation` 与 `managed` 模块仍是 `#[cfg(windows)]`。
- **D 与 F 中的 `not(windows)` 是已有回退路径**：如 `checkpoint::process_alive`、`wait` 的 Condvar、`frames` 的堆 `Pixels`、`host/testing::machine_load` 返回 `None`。五条分支只给 Linux 增加了进程组/pgrep 检查与测试夹具，不改变隔离策略。
- 其余受管相关项在 Linux 上直接不参与编译，因此不会变成“先放行再拒绝”的半实现。

## 3 · 五条分支的覆盖、改动与实测

### 3.1 `codex/linux-core-support`（a827105e，merge-base 09fe66b5，1 提交 / 7 文件）

- 把 `Slot::routes_to`、`RoutingPlan`、`ContractMove`、`Kernel::{retarget_allowed, retarget_program, prepare_routes, commit_routes, bound_triggers}` 从 `#[cfg(windows)]` 的 `kernel/src/managed.rs` 原样搬到新增的无条件 `kernel/src/routing.rs`，`lib.rs` 加 `mod routing`。这是 `contract_slots` 可在 Linux 编译的关键，不是放宽 managed 隔离。
- `managed_lifecycle.rs` 给 Windows-only import、fixture、helper、测试逐项加 `#[cfg(windows)]`，把 `Sha256` / `hex` / `sha256` / `sha256_file` 等纯哈希接口留在跨平台区；Linux 上该 suite 只剩 `sha256_matches_known_vectors`。
- `change_watch.rs` 增加 `advance_with_frames`，两处 `advance_ms` 改为等脚本化帧 `requests == replies` 后再推进（`saturated_shared_watcher…`、`a_waiting_change_coalesces…`）。
- `.github/workflows/ci.yml` 的 `core` 增加 `windows-latest` + `ubuntu-latest` 矩阵、给 contract 检查加 `--test contract_slots`、Linux 单独跑 `managed_lifecycle`；`docs/TESTING.md` 增加 Linux 段落。（这是该上游分支自身的提交；整合分支已把 live workflow 还原到 `origin/main`，这些 workflow 改动只保留在 `scripts/linux-ci-draft.patch` 草案中，见 §5、§9。）
- **实测：** 该 head 单独 `cargo check --all-features --all-targets` 在 WSL2 通过（37.38s）；合并后 `contract_slots` 15/15、`managed_lifecycle` 1/1、两条 `change_watch` 1/1。
- **缺口：** 分支自身没有 CI 运行。两条 `change_watch` 在我们这里的 main 上也通过，所以在本机没有复现出它们修复的失败，只能确认改动后仍通过。

### 3.2 `codex/linux-local-page-urls`（2b8576cf，merge-base fb70c797，1 提交 / 6 文件）

- 新增 `kernel/src/adapter/file_url.rs` 与导出 `adapter::local_file_url`：Unix 按 `OsStr` 原始字节 percent-encode（空格、`#`、`%`、`?`、`\`、非 UTF-8 都保留/转义为原文件名语义），Windows 仍走 `to_string_lossy().replace('\\', "/")` 及 `//?/` 处理。
- `hr-host.rs` 的 `page_url`、`host/testing.rs` 的性能夹具、`host_process.rs` 的 `the_documented_example_runs` 改用该函数；`docs/CONFIG.md` 说明本地文件 URL 写法；新增 `#[cfg(all(test, unix))]` 与 `#[cfg(unix)]` 的 `host_process` 边界测试（用 Node `pathToFileURL` 对照）。
- **实测：** `--lib file_url` 2/2，`host_process local_page_url_preserves_unix_file_names_at_the_adapter_boundary` 1/1 通过。
- **缺口：** 未单独编译该分支；其三个 `#[cfg(unix)]` 测试在 Windows 不会运行（预期）。

### 3.3 `codex/linux-frame-probe`（a9c9bd29，merge-base fb70c797，1 提交 / 1 文件）

- `w7_program_frames.rs` 的 `probe_once` 改为先循环 `host.step(NOW)`（最多 500 次、每次 sleep 1ms）直到 `host.scene().observed`，断言场景已观察且 epoch 与 frame 的一致，再 `publish_in_scene(frame, generation)`；随后 `for _ in steps` 消费同一个 `steps = 0..500` 迭代器的剩余步数（两段合计不超过 500 步，不是再加 500 步），每一步用同一个 frame 与 generation。它修的是 Linux 上程序可能在第一次 device scene reply 前运行、旧 epoch 帧被正确拒绝的时序。
- **实测：** main 上该 suite 2 passed / 1 failed（`a_program_with_view_and_no_capture_feed_reads_the_whole_latest_frame` panel `VIEW reads the latest published frame`）；合并后 3/3 通过。
- **缺口：** 仅改了测试夹具，没有业务代码变化；未在 Windows 重跑（它保留 `.scene` 与 generation 的语义断言）。

### 3.4 `codex/linux-browser-fixtures`（dca523e0，merge-base fb70c797，4 提交 / 10 文件）

- `browser/adapter.mjs` 仅在 `process.platform === "linux" && channel === "system-chromium"` 时显式 `executablePath: "/usr/bin/chromium"`（临时与持久 profile 都传），其余 channel 仍由 Playwright 解析；不自动切换浏览器。`adapter-launch.test.mjs`（新增）检查 `--channel system-chromium` 的 hello/bye（无 `/usr/bin/chromium` 时 skip）。
- `adapter.test.mjs` 增加 `HRT_TEST_SYSTEM_CHROMIUM=1` 模式：在 `127.0.0.1` 临时端口 serve 3 个固定本地 HTML，适配器用 `--channel system-chromium`；并加强进程退出/待决请求拒绝、启动错误诊断、键盘日志不推走拖拽目标等测试。`adapter-fixture.html` 固定 `#keys-out` 高度。
- `package.json` 新增 `test:adapter:linux`、`test:host-process:linux`；`kernel/tests/fixtures/capture_browser.rs` 为 7 个 host-process 用例在 `HRT_TEST_SYSTEM_CHROMIUM=1` 时把 device 改成 `about:blank` + system-chromium，不改其他需要页面内容/导航/点击的用例；`host_process.rs` 对应改用 `viewport_config`，对 `programs.managed` 在非 Windows 期望 `managed programs need Windows`；`recovery_operator_contract.rs` 同样改 viewport。`docs/ADAPTER-PROTOCOL.md`、`docs/TESTING.md` 有说明。
- **实测：** 无。WSL2 没有 `/usr/bin/chromium`；`node --test browser/adapter-launch.test.mjs` 的可用性判断会 skip。
- **缺口：** 这一支的浏览器行为完全没有本地证据，也没有 CI；它改动最多（4 个提交/10 文件），风险最高。需要在有 system Chromium 的 Debian/Linux 上跑 `node --test browser/adapter-launch.test.mjs`、`npm run test:adapter:linux`、`npm run test:host-process:linux` 才可声称覆盖。

### 3.5 `codex/linux-w0-process-checks`（755f86ec，merge-base fb70c797，3 提交 / 6 文件）

- 新增 `kernel/tests/fixtures/linux_group.rs`（`process_group(0)` / `pgrep --pgroup`）与 `linux_pids.rs`（带 fail-closed 的 `pgrep` helper：只有 status 1 + 空输出才算“无成员”，否则断言失败）。`w0_process.rs` Linux：`linux_snapshot(host_pid)` 读 `/proc/<pid>/status` 的 `NSpgid`、`exe`、`cmdline`；用私有进程组验证残留；`node_processes` 保留 Windows 路径；非 Windows/Linux 仍空回退。`acceptance_strict.rs` 的 `leftover_processes` 在 Linux 用 `linux_group::members(host_pid)`。`host_process.rs` 新增 `live_devices(marker)`（`pgrep --full /<marker>/` + `/proc/<pid>/exe` basename）与 Linux 并发 profile 隔离测试。`docs/TESTING.md` 增加 Linux `pgrep`/procfs 说明。
- **实测：** main 上 `w0_3f_exit_refuses_panel_port_and_leaves_no_host_or_adapter_process` 失败（`the host process is in the external snapshot`）；合并后 `w0_process` 8/8 通过（32.33s，`--test-threads=1`），包含 `linux_snapshot_tracks_a_surviving_group_member_without_counting_a_parallel_run`。
- **缺口：** `acceptance_strict`（resident）与 `acceptance_wave2` 只改了辅助函数，没有在本环境执行；它们需要 release build 且时间较长。

## 4 · 本分支的合并与实测记录

本地 `dsh/linux-portability`（从 `main` `3ec81e0d`）的合并先后：`core-support` → `local-page-urls` → `frame-probe` → `browser-fixtures` → `w0-process-checks`（五个 `--no-ff` merge commits，父提交与上游 head 完整保留）。之后本分支追加：本报告、[scripts/verify-linux-portability.sh](../../scripts/verify-linux-portability.sh)。原计划的 workflow 改动只保存在 [scripts/linux-ci-draft.patch](../../scripts/linux-ci-draft.patch) 草案；live `.github/workflows/ci.yml` 与最新 `origin/main` 相同（见 §5、§9）。

**环境（WSL2，仅作 Linux 用户态证据）：** Ubuntu 22.04.5 LTS x86_64，Linux 6.6.114.1-microsoft-standard-WSL2，rustc/cargo 1.99.1，gcc 10.5.0，node v22.23.1，npm 10.9.8，pgrep（procps），`/usr/bin/chromium` 不存在。**未使用 Linux 真机或 Debian 机器。**

| 检查（合并后的工作树） | 结果 |
| --- | --- |
| `cargo check --locked --manifest-path kernel/Cargo.toml --all-features --all-targets` | 通过（40.92s，0 error） |
| `cargo test … --all-features --test contract_slots` | 15 passed / 0 failed |
| `cargo test … --all-features --test managed_lifecycle` | 1 passed / 0 failed（Windows-only 部分按 cfg 不编译） |
| `cargo test … --all-features --test w7_program_frames` | 3 passed / 0 failed |
| `cargo test … --all-features --test change_watch saturated_shared_watcher_keeps_the_waiting_peer_ahead_of_newer_changes` | 1 passed |
| `cargo test … --all-features --test change_watch a_waiting_change_coalesces_without_recharging_and_rechecks_burst_or_revoke` | 1 passed |
| `cargo test … --all-features --lib file_url` | 2 passed |
| `cargo test … --all-features --test host_process local_page_url_preserves_unix_file_names_at_the_adapter_boundary` | 1 passed |
| `cargo test … --all-features --test w0_process -- --test-threads=1` | 8 passed / 0 failed（32.33s） |
| `npm ci --ignore-scripts --no-audit --no-fund && npm test` | 30 个 `test result: ok` 行，合计 1201 passed / 0 failed / 1 ignored，退出 0 |

**没有运行 / 不能算通过的部分：** 任何需要 `/usr/bin/chromium` 的适配器或 host-process 测试；`acceptance_strict` 与 `acceptance_wave2`；`npm run test:resident`；`npm run test:browser` / `npm run test:ring2`；Windows 测试套件；任何 GitHub Actions 运行；任何 Debian 机器。WSL2 的 Node 版本低于文档要求的 24。

## 5 · CI 草案：当前 token 无 `workflow` scope，需维护者应用后由 Actions 验证

lead 尝试推送本分支时被 GitHub 拒绝：当前 OAuth App token 没有 `workflow` scope，不允许更新 `.github/workflows/ci.yml`。因此本分支**不修改 live workflow，也不声称 CI 已接线**：`.github/workflows/ci.yml` 已恢复为最新 `origin/main` 的内容（`origin/main` 现为 `f2325512`；其 ci.yml blob `d36d64315699bf63790a9fddad5ee35423ca1dbf` 与 `4bea9c9d`、`6c44faed` 的相同）。

原先 core-support 分支与本地追加计划对 `.github/workflows/ci.yml` 的全部改动，已完整保存在 [scripts/linux-ci-draft.patch](../../scripts/linux-ci-draft.patch)。它是以最新 `origin/main` 的该文件为基线的统一 diff，不包含其他文件；维护者可在仓库根目录审阅并应用：

```sh
git apply --check scripts/linux-ci-draft.patch
git apply scripts/linux-ci-draft.patch
```

`git apply --check` 已对本分支恢复后的 live 文件验证可应用（exit 0）；**未**把补丁应用到 live 文件或提交 workflow 变更。草案包括：`core` 增加 `windows-latest` + `ubuntu-latest` 矩阵、文档/contract 检查加 `--test contract_slots`、Linux 单独跑 `managed_lifecycle`，以及仅 Linux 的 `Check Linux process shutdown and frame fixtures` 步骤，依次运行：

```sh
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test w7_program_frames
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test host_process local_page_url_preserves_unix_file_names_at_the_adapter_boundary
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test w0_process -- --test-threads=1
```

这些命令都在上面的 WSL2 实测中通过，不需要 Chromium。**只有维护者用具备 `workflow` scope 的凭据应用草案并推送后，`Core checks` 才会在 PR / push 上实际运行；目前没有任何 GitHub Actions 结果可引用。** 浏览器夹具仍未接入草案：它依赖 `/usr/bin/chromium`，本环境没有，无法验证。

## 6 · Debian Codex 的一轮验证

在包含本分支的检出的仓库根目录执行单条命令（脚本会自动定位仓库根）：

```sh
bash scripts/verify-linux-portability.sh
```

脚本不安装系统包、不需要账号/密钥、不调用模型。先决条件（Debian）：`sudo apt-get install -y build-essential pkg-config libssl-dev procps git`、stable Rust（rustup）、Node.js 24（文档要求；低于 24 只警告，WSL2 22.23.1 上 `npm test` 通过）、以及挂载的 `/proc`。首次需要访问 Cargo 与 npm registry。

脚本依次：0 环境自检 → 1 `cargo check` 全特性全目标 → 2 `contract_slots` → 3 `managed_lifecycle` → 4 `w7_program_frames` → 5 两条 `change_watch` → 6 `file_url` 单测与 `host_process` Unix URL 边界 → 7 `w0_process` 单线程 → 8 `npm ci` + `npm test` → 若 `/usr/bin/chromium` 可执行，再跑 `HRT_TEST_SYSTEM_CHROMIUM=1 node --test browser/adapter-launch.test.mjs`、`npm run test:adapter:linux`、`npm run test:host-process:linux`；否则明确打印 `SKIPPED`（不可算作通过）。

**报告期望：** 最后一行 `All non-skipped checks finished. SKIPPED lines, if any, are not passes.`；若没有 Chromium，必须把 `SKIPPED: /usr/bin/chromium is not executable` 原样带入结论。若任一步失败，`set -euo pipefail` 会让脚本非零退出并保留失败命令的日志。

**本次 WSL2 预演：** 已在合并后的副本上用同一脚本从 step 0 执行到 `done`，`SCRIPT_EXIT=0`；日志有 38 个 `test result: ok` 行、合计 1233 passed / 0 failed / 1 ignored（含前面逐项与 `npm test` 的重复计数；ignored 为既存 `phase12_microbench_materialize_owned_vs_shared`），唯一跳过的是 `/usr/bin/chromium` 的浏览器步骤。仍是 WSL2，不是 Debian 机器或 CI。

## 7 · 阻塞项与建议

1. **PR/CI 为空与 `workflow` scope 是当前阻塞。** 五条上游分支都没有 PR/CI；lead 推送本整合分支被 GitHub 拒绝，因为当前 OAuth App token 没有 `workflow` scope。已按 §5、§9 把 live `.github/workflows/ci.yml` 恢复为最新 `origin/main`，并把 Linux CI 改动移到 `scripts/linux-ci-draft.patch` 草案。只有维护者用具备 `workflow` scope 的凭据应用草案并推送后，`ubuntu-latest` 矩阵才会首次在 Actions 运行；在那之前不要把本报告当作 CI 通过。
2. **浏览器夹具未验证。** 这是唯一一个完全没跑的较大改动面；需在安装了 system Chromium（`/usr/bin/chromium`）的 Debian 上运行第 3.4 节的三条命令，或在 CI runner 上安装/指向 system Chromium。
3. **未运行的重型 Linux 用例：** `acceptance_strict` 与 `acceptance_wave2` 的进程清理改动（W0 分支）只做了编译和 `w0_process` 的等价路径验证；`cargo test --release --test acceptance_strict -- --test-threads=1`（resident）应作为下一轮 Linux 验证。
4. **环境限制：** 所有实测是 WSL2 Ubuntu 22.04.5，不是 Linux 真机/Debian；Node 22.23.1 而非文档的 24；Windows 回归没有在合并后重跑（CI 的 windows-latest 会覆盖 `cargo check` + `npm test` 等，但仍需 PR 运行）。
5. **后续可选补丁：** 把 Linux 浏览器夹具接到 CI（需要先解决 runner 的 system Chromium 路径），或把 Windows/Linux 都格式化的 `acceptance_strict` 重型用例加入定期运行。当前不扩大范围。

## 8 · 2026-12-30 追加：合入新 main 4bea9c9d（15 提交，#206–#220）

**基线变化。** 盘点完成后 `origin/main` 从 `3ec81e0d` 前进 15 个提交到 `4bea9c9d479dd590a033a0747749193acfada88d`（#206–#220）。本地 `dsh/linux-portability` 已用 `--no-ff` 合入该 main：merge commit `18cebd379d37a0040c012dff29c1631adff93afa`（第一父 `f6adafa508ff71b7a0fb2c2c9fecce3a8443497d`，第二父 `4bea9c9d`）。冲突只有两个文件；其余改动自动合并，最终树保留 main #206–#220 与五条 codex Linux 分支双方的内容。

**冲突解决（保留双方语义）：**

- `kernel/src/bin/hr-host.rs`（顶部 `use`）：采用 main 的新结构，去掉顶层 `DeviceRequest` / `ReleaseRequest`（生产路径已改为 `host.bridge_mut().release_all_for_shutdown(...)` 等 bridge API；`DeviceRequest` 仅在 main 新增的 `#[cfg(test)] mod stop_receipts` 内局部导入）；保留 codex 的 `local_file_url`，最终为 `adapter::{StdioAdapter, StdioOptions, local_file_url}`。main 的 `prepared.device` / `StdioAdapter::spawn_command` 等全部保留。
- `browser/adapter.test.mjs`：
  - 头部注释合并 main 的 `HRT_TEST_CHANNEL=msedge` 说明与 codex 的 loopback fixtures 说明。
  - 保留 main 的 `CHANNEL`、`BROWSER_IMAGE`、`browserPids()`、`adapterArgs()` 结构与 engine 断言；codex 的 `channel` 数组并入 `adapterArgs()`：`server ? ["--channel", "system-chromium"] : CHANNEL ? ["--channel", CHANNEL] : []`。`Adapter.start` 与失败启动测试都统一调用 `adapterArgs(...)`。
  - 新增 `EXPECTED_CHANNEL = server ? "system-chromium" : CHANNEL || "chrome"`。`hello.caps.engine.channel` 按它断言；`/^Edg\//` 只在期望 msedge 时断言、`/^Chrome\//` 只在默认 `chrome` 时断言；system-Chromium 模式只保留通用的 `product`/`version` 格式断言（本地无 Chromium 可证实际 product 名称，未把未验证的字符串写死）。
  - 失败启动用例保留 codex 的 `missing = server ? "http://127.0.0.1:0/" : new URL("./no-such-page.html", import.meta.url).href`（404 在 loopback 不算导航失败），并把值传给 `adapterArgs(missing)`，同时保留 main 新增的 `--channel` 逻辑；`Adapter.start` 仍期望启动错误以 estop/诊断呈现。
  - 保留 main 的 Edge 通道、engine 上报、viewport/scale 测试，以及 codex 的启动失败/退出拒绝、拖拽目标布局、loopback fixture server 与新增键盘历史测试。

**计数漂移（旧 vs 新）。** §2 的 77/102 是任务指定的旧基线 `3ec81e0d` 口径。对 `4bea9c9d` 重新 `git grep -n -E 'cfg.*windows' origin/main -- kernel/src kernel/tests`：`kernel/src` 91 行（+14）、`kernel/tests` 103 行（+1，`kernel/tests/adapter.rs`）。当前合并树：`kernel/src` 91 行、`kernel/tests` 129 行（新 main 的 103 + 本分支 Linux 门控补齐的 26）。此后引用 77/102 必须注明旧基线；新 main 请用 91/103。

**合并后的 WSL2 验证（同为 Ubuntu 22.04.5、Rust 1.99.1、Node 22.23.1；非真机、非 Debian、非 CI）：**

- `cargo check --locked --all-features --all-targets --manifest-path kernel/Cargo.toml`：0 error，43.52s。
- 完整 `bash scripts/verify-linux-portability.sh` 在合并后的树上重新执行，**第二次运行 `SCRIPT_EXIT=0`**：38 个 `test result: ok` 行，**1249 passed / 0 failed / 1 ignored**；唯一 skipped 仍是 `/usr/bin/chromium`。其中 step 8 `npm test`：30 个结果行，**1217 passed / 0 failed / 1 ignored**。
- **第一次完整运行**在 step 8 的 `recovery_process` 中 `device_dispatch::program_second` 超时失败（该 suite 42.16s；同快照单独重跑 `recovery_process` 是 21/21 passed、3.38s；单测单独 1 passed、0.30s；第二次完整运行通过）。保留为 WSL2 重负载下的既存时序型 flake 记录：不修改断言/超时来掩盖，也不把它计为通过。
- **1 个既存 ignored：** `host::assembly::tests::phase12_microbench_materialize_owned_vs_shared`（`3ec81e0d` 已存在；日志：`Phase12 profiling microbench: run explicitly with --ignored --nocapture`）。报告 §4 的 1201（`npm test`）与 1233（旧脚本）以及本节的 1217、1249 均是 passed 数，均不含这一条；0 failed 不等于所有用例全部执行。
- 当时仍未验证：依赖 system Chromium 的浏览器适配器与 7 个 host-process 检查（本环境没有 `/usr/bin/chromium`）；`acceptance_strict` 与 `acceptance_wave2` 未运行；Windows 回归未在合并后重跑；任何 CI/PR 运行、Debian 机器。（第二轮已在 §10 用 Chrome for Testing 实跑 Chromium 步骤；其余边界仍见 §10。）

## 9 · 2026-12-30 追加：`workflow` scope 阻塞后的最小重编

- lead 推送本分支时被 GitHub 拒绝：当前 OAuth App token 没有 `workflow` scope，不能更新 `.github/workflows/ci.yml`。为不丢已计划的 Linux CI 改动，本轮只做最小重编。
- 先 `git fetch origin main`：`origin/main` 已是 `f232551221f136b69d8373bf94e5a527b3a32bd0`（不是 `6c44faed` / `4bea9c9d`）。其 `.github/workflows/ci.yml` 的 blob 为 `d36d64315699bf63790a9fddad5ee35423ca1dbf`，与 `4bea9c9d`、`6c44faed` 的完全一致。本分支把 worktree/index 中该文件恢复为该 blob，`git diff origin/main -- .github/workflows/ci.yml` 为空；本轮不合并 `f2325512` 的其余改动。
- 本分支相对 `origin/main` 原来对 workflow 的全部 delta 保存为 [scripts/linux-ci-draft.patch](../../scripts/linux-ci-draft.patch)：它是以最新 `origin/main` 的 `.github/workflows/ci.yml` 为基线的统一 diff，可从仓库根直接 apply。在恢复后的 live 文件上 `git apply --check scripts/linux-ci-draft.patch` 退出 0；**没有 apply、没有提交任何 workflow 变更**。
- 报告 §5、§7 及 §3.1、§4 的 CI 表述已改；凡提原计划 workflow 改动均指向草案，口径为“当前 token 无 `workflow` scope，CI 草案随 PR 交付，需维护者应用后由 Actions 验证”。**CI 并未接线，也没有任何 Actions 运行结果。**
- 本轮只撤销 live workflow 变更、新增草案、改报告；Rust/JS 源码、依赖与 `scripts/verify-linux-portability.sh` 未变。§8 的 WSL2 结果仍是当时最后一次完整验证的证据（代码树基于 `18cebd37`），因此本轮未重跑完整 WSL。（第二轮 §10 已在 `9af13441`/`6ac9fe48` 的合并树与强化脚本上重跑全套。）

## 10 · 2026-12-30 第二轮：真实 Chromium 实跑、防 0-test 假绿与最新 main 合并

**浏览器环境安装（WSL2 Ubuntu 22.04.5 x86_64，仍不是 Debian/真机/CI）。** `apt-cache policy chromium` 在 Ubuntu 22.04 没有候选；`chromium-browser` 是 snap 过渡包，未采用。改为安装官方 **Chrome for Testing Stable `159.0.8154.112`**（从 `googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json` 取得 linux64 zip，下载并解压到 `/opt/chrome-for-testing/chrome-linux64/`），用 apt 安装 Chrome 运行库（`libnss3`、`libnspr4`、`libatk*`/`libatspi2.0-0`、`libgbm1`、`libasound2`、`libpango-1.0-0`、`libcairo2`、`fonts-liberation` 等），再 `ln -sfn /opt/chrome-for-testing/chrome-linux64/chrome /usr/bin/chromium`。冒烟确认：`/usr/bin/chromium --version` 输出 `Google Chrome for Testing 159.0.8154.112`，`--headless --no-sandbox --dump-dom` 输出 HTML 且退出 0。`/usr/bin/chromium` 是指向 Chrome for Testing 的符号链接。

**最新 main 干净合入。** fetch 后 `origin/main` 为 `3e8b2942f3863d09e9c99c1c9e597c9214fea2c7`（相对上次合并基线 `4bea9c9d` 为 77 提交，99 files / +17545 −837）。先 `git merge-tree --write-tree --messages HEAD origin/main` 退出 0（只有 Auto-merging，没有冲突），再 `--no-ff` 合并为 `9af134417cc2d2d0e6363f832d235b7775b73387`（第一父 `fedc57d0`，第二父 `3e8b2942`，tree `6ac9fe48d6674ef9a31ea13c61486192497f42e8`，等于 merge-tree 的结果）。本分支未手工编辑 `browser/adapter.mjs`；main 的更新（包含 #317）由自动合并带入，并在下面全套实跑通过。`gh pr view 317` 现为 `state=MERGED`（提交 `e9e9fa18` 已在 origin/main）。live `.github/workflows/ci.yml` 仍是 `origin/main` 的 blob `d36d64315699bf63790a9fddad5ee35423ca1dbf`，`scripts/linux-ci-draft.patch` 对它的 `git apply --check` 仍退出 0；本轮没有改 live workflow。新 main 的 `cfg.*windows` grep 仍为 src 91 / tests 103，合并树为 src 91 / tests 129。

**`scripts/verify-linux-portability.sh` 的防假绿强化（未改 timeout 或任何断言；本轮没有改 tests）。**
- `run_cargo_tests` 用 `tee` 保留输出并检查：退出码 0、libtest `test result:` 行数精确等于预期、passed 精确等于预期、failed 为 0。筛选测试用 `--exact`；`file_url` 两个用例改按完整测试名分别执行。锁定：`contract_slots` 15、`managed_lifecycle` 1、`w7_program_frames` 3、两条 `change_watch` 各 1、两条 `file_url` 各 1、`host_process` 本地 URL 边界 1、`w0_process` 8。
- `run_node_tests` 解析 Node TAP 摘要并要求 tests/pass 与预期精确相等且 failed/cancelled/skipped/todo 均为 0：`adapter-launch` 2/2，`adapter:linux` 60/60。`npm test` 另外用 `check_cargo_result` 查 34 个 libtest 结果行、1328 passed / 0 failed / 1 ignored，并用 `check_node_result` 查 `desktop-adapter` 11/11。`npm run test:host-process:linux` 查 2 个结果行、7 passed（`host_process` 6 + `recovery_operator_contract` 1）/ 0 failed。
- **负向自测：** 把脚本复制到同目录，仅将第一条 `change_watch` 的 `--exact` 测试名替换为不存在的名字后运行。cargo 仍报 `test result: ok. 0 passed; 0 failed; ... 66 filtered out` 且退出 0，但脚本打印 `FAIL: [change_watch-saturated] expected 1 libtest result line(s) with 1 passed and 0 failed; saw 1 line(s): 0 passed, 0 failed, 0 ignored.` 并**退出 1**。强化前这会假绿；现在是明确失败。测试副本已删除，未改 tests。预期数与所测树的测试集合绑定；后续 suite 真有新增时须评审后更新计数，不能以放宽断言/超时过关。

**强化脚本 + 合并后的 WSL2 全套结果（tree `6ac9fe48`，Rust 1.99.1，Node 22.23.1）。**
- 完整运行（WSL2 临时日志）：**`SCRIPT_EXIT=0`，无 `SKIPPED` 行，无 `FAIL` 行**；所有 `COUNT` 守卫通过。运行副本只比最终文件少顶部注释（随后只改注释，`bash -n` 通过）。
- libtest：45 个 `test result: ok` 行，**1367 passed / 0 failed / 1 ignored**。其中 step 8 `npm test` 34 行 = 1328 passed / 0 failed / 1 ignored；其余定向步骤合计 9 行 / 32 passed；step 9 `host-process:linux` 2 行 / 7 passed。
- Node TAP：`desktop-adapter` **11/11**；`adapter-launch` **2/2**（真实 system Chromium 的临时与持久 profile）；`adapter:linux` **60/60**（此前 SKIPPED 的整条 Linux 浏览器适配器套件）；三次报告的 fail/cancelled/skipped/todo 都是 0。
- **此前 SKIPPED 的三组浏览器命令本次已真实执行并通过**：`HRT_TEST_SYSTEM_CHROMIUM=1 node --test browser/adapter-launch.test.mjs`（2）、`npm run test:adapter:linux`（60）、`npm run test:host-process:linux`（7）。不再有浏览器跳过项。

**仍存在的边界（不是跳过项，但不算已验证）：** 1 个既存 `host::assembly::tests::phase12_microbench_materialize_owned_vs_shared` 仍是 ignored（未计入 1328/1367）；`acceptance_strict` / `acceptance_wave2`、release resident 与 `npm run test:browser` 仍未运行；Windows 回归未重跑；没有 CI/PR Actions 结果（token 无 `workflow` scope）；没有 Debian 真机验证；WSL2 的 Node 仍为 22.23.1（文档要求 24，仅警告）；Chrome for Testing 159 不是发行版 chromium 包。

## 11 · 2026-12-30 第三次更新：合入 main 40976cf2、docs/TESTING.md 冲突解决与 a640ebac 全套复跑

**新 main。** `origin/main` 从 `3e8b2942` 再前进 11 个提交到 `40976cf2aa3ff605177d270fa9dc72efcb8873cd`（相对 3e8b：18 files，+2562/−53）。lead 已将它合入本分支：**`a640ebac7bb5df1117272e4436ea3b30716d41ce`**，第一父 `e4ba558fe2c6c89d32c37fdf1f23a419706257c4`，第二父 `40976cf2`，tree `3bc5dec3a9ee98c8fc1a1535c4f7ccc0e4aebad4`。

**冲突解决复核（没有覆盖他人改动）。** `git merge-tree --write-tree --messages e4ba558f 40976cf2` 退出 1，唯一冲突是 `docs/TESTING.md`（自动结果树 `5ef58059…`）；提交后的 `a640ebac` 与自动结果树之间 `git diff --name-status` **只有 `docs/TESTING.md`** 不同。即其他所有文件都是自动合并的原样，没有手工覆盖。冲突处是分支旧句 `The host browser checks above require Google Chrome…` 对 main 的新段 `Install the browser you want to test. Chrome is the default. Both Chrome and Microsoft Edge exercise the Chromium adapter…`。解决为：保留 main 的新段，紧接着保留分支的三段 Linux 说明（`node --test browser/adapter-launch.test.mjs`；`npm run test:adapter:linux`；`npm run test:host-process:linux`），保留 `In a container, use an init process…`，移除旧 Google Chrome 句。相对 merge-base `3e8b2942` 逐行核对：main 新增的 5 行全部存在；分支新增的 27 行中仅缺被有意移除的旧句；main 删除的 4 行均不再出现；没有冲突标记。main 在 `TESTING.md` 的其它新内容（`test:ring2` / `test:browser` 两行更新、`HRT_TEST_CHANNEL=msedge npm run test:ring2`、synthetic Node suites 与 desktop 说明）全部保留，分支的 `### Linux and Windows` 与 `### Host and adapter shutdown` 也完整。

**计数守卫对 main 新增测试的正确响应。** 把 `a640ebac` 的 `git archive` 解到干净 WSL2 目录并原样跑脚本：step 0–7 通过；step 8 `npm test` 本身为 34 个 libtest 行、**1344 passed / 0 failed / 1 ignored**、所有 TAP 正常，但旧预期 1328 不匹配，脚本按设计打印 `FAIL: [npm-test] expected 34 libtest result line(s) with 1328 passed and 0 failed; saw 34 line(s): 1344 passed, 0 failed, 1 ignored.` 并 **`SCRIPT_EXIT=1`**（没有掩盖成绿）。核对 main 的新增用例：`host_llm` 149→151（+2）、`recovery_process` 61→73（+12，新增 `combined_*` 场景）、`evaluate_program_routes` example 10→12（+2），合计正好 +16；其余 suite 计数与行数不变。因此只把 `scripts/verify-linux-portability.sh` 中 `npm-test` 的预期 passed 数 **1328→1344**（预期行数仍 34）；这是本轮唯一的非 docs 改动，未放宽断言或超时，未改任何 tests。

**更新后的完整 WSL2 复跑（a640ebac archive 解到干净的临时目录；Chrome for Testing 159.0.8154.112 已在 `/usr/bin/chromium`）。**
- 结果：**`SCRIPT_EXIT=0`，无 `SKIPPED` 行、无 `FAIL` 行**；全部 14 条 `COUNT` 守卫通过。
- libtest：45 个 `test result: ok` 行，**1383 passed / 0 failed / 1 ignored**。step 8 `npm test`：34 行 / **1344 passed / 0 failed / 1 ignored**；step 9 `host-process:linux`：2 行 / 7 passed；定向步骤 9 行 / 32 passed。
- Node TAP：`desktop-adapter` 11/11；`adapter-launch` 2/2；`adapter:linux` 60/60；所有报告的 fail/cancelled/skipped/todo 均为 0。原先 SKIPPED 的三组 Chromium 命令仍全部真实执行并通过（2 + 60 + 7）。
- **负向校验复跑**：在 a640ebac 快照复制脚本、仅把第一条 change_watch 的 `--exact` 名替换为不存在的名字；cargo 报 `0 passed; 0 failed; 66 filtered out` 退出 0，但脚本在 step 5 报 `FAIL: [change_watch-saturated] expected ... 1 passed ... saw ... 0 passed` 并 **退出 1**。副本随后删除。

**仍有边界（同 §10）：** 无浏览器 SKIPPED；1 个既存 ignored（`phase12_microbench_materialize_owned_vs_shared`）仍 non-pass；`acceptance_strict` / `acceptance_wave2`、release resident、`npm run test:browser`、Windows 回归、CI、Debian 真机仍未验证；WSL2 Node 22.23.1；浏览器为 Chrome for Testing 159，非发行版 chromium。

## 12 · 2026-12-30 第四轮：Node24、剩余 acceptance/resident/browser 套件与最新 main 31a81472

**轮前 GitHub 核对。** 查询时 GitHub 有 59 个 open PR。与我们的脚本、报告及本轮测试目标相比：只有 PR #248 自身触及 `scripts/verify-linux-portability.sh`、`scripts/linux-ci-draft.patch`、本报告和 `acceptance_strict`；开放 PR #337 改 `browser/adapter.mjs`、`docs/TESTING.md`、`kernel/src/host/testing.rs` 等（本轮未碰这些文件），开放 PR #372 改 recovery_process 测试与 `docs/RECOVERY.md`。没有发现必须让路的交叉。轮前 #248 状态为 `OPEN / MERGEABLE / CLEAN`，head `ec097335`，base `40976cf2`，`Core checks / core` 为 SUCCESS——该 CI 结果只对应 `ec097335`，本轮新提交尚未 push，不能算它们的 CI。

**最新 main 合并。** fetch 后 `origin/main` = `31a8147295f5eebde73c69ecf27c0a2badbe7ff4`，相对 `40976cf2` 为 10 个提交（12 files，+3656/−1；除 `docs/RECOVERY.md` 外都是新增/更新的 recovery_process 测试）。先 `git merge-tree --write-tree --messages HEAD origin/main` **exit 0、无冲突**；再 `git merge --no-ff --no-edit origin/main` 成功：**merge commit `66ecebfaec93faccf6436db784457e8236f925f6`**，第一父 `ec09733529d2e4b3042955a355e272ac3c6892c9`，第二父 `31a81472`，tree `6cf55ff8c94db0c80e50c34307e0ceb040dbc7bb`（等于 merge-tree 结果）。随后完整测试固定在以该 HEAD 的 `git archive` 解出的干净 WSL2 副本。

**Node 24 测试环境。** 从 nodejs.org 官方 index 取最新 v24 行，下载 `node-v24.24.0-linux-x64.tar.xz` 并解压到 `/opt/node24`（仅测试 shell 用 `PATH=/opt/node24/bin:$PATH` 前置；`/usr/bin/node` 的系统默认仍是 v22.23.1，未替换）。确认 `node -v` = **v24.24.0**、`npm -v` = **11.21.3**；`/usr/bin/chromium --version` 仍为 **Chrome for Testing 159.0.8154.112**。所有本轮命令都使用该 Node24 PATH 和合并后 archive；release 与 debug 共用一个 WSL2 临时 `CARGO_TARGET_DIR`。

**Node24 verify 首跑与两处真实的脚本兼容修复（未改产品代码、断言、超时或 tests）。**
- Node24 PATH 下原样运行 `scripts/verify-linux-portability.sh`：step 0–7 通过；step 8 `npm test` 本身 34 个 libtest 行 / **1364 passed / 0 failed / 1 ignored**，但脚本 `npm-test` 预期仍为 1344，按要求打印 `FAIL: [npm-test] expected 34 … 1344 … saw … 1364 passed, 0 failed, 1 ignored.` → **exit 1**。逐 suite 对比只有 `recovery_process` 73→93（+20；来自 main 的 10 个新 `combined_*` 模块），其余不变。故把预期 passed 数 **1344→1364**（行数仍 34）。
- 重跑：`npm-test` 计数守卫通过，但 `check_node_result` 对 `desktop-adapter` 报 `saw tests=0 pass=0…` → **exit 1**。查日志，实际 Node24 测试已 11/11 通过，只是 Node24 默认 **spec reporter** 输出 `ℹ tests 11 / ℹ pass 11 / ℹ fail 0…`，而 Node22 是 TAP `# tests 11…`。这是我们的验证脚本对 Node24 的兼容 bug（不是产品失败）。修 `check_node_result` 的 awk，使六个摘要字段同时接受 `#`（Node22 TAP）与 `ℹ`（Node24 spec），并同步注释；未放宽计数要求。
- **最终 Node24 verify：`SCRIPT_EXIT=0`，无 `SKIPPED`、无 `FAIL`。** 45 个 libtest 结果行：**1403 passed / 0 failed / 1 ignored**（对比 a640 的 1383：+20 新 main 测试）。细分：npm-test 34 行 / 1364 passed / 0 failed / 1 ignored；定向步骤 9 行 / 32 passed；host-process:linux 2 行 / 7 passed。Node24 spec 摘要：desktop-adapter **11/11**、adapter-launch **2/2**、adapter:linux **60/60**，fail/cancelled/skipped/todo 全 0；日志 step0 明示 node v24.24.0、npm 11.21.3、chromium 159。
- **负向校验（Node24 快照）通过：** 复制脚本、仅把第一条 change_watch 的 `--exact` 名称改成不存在的名字；cargo 报 `0 passed; 0 failed; 66 filtered out` 退出 0，脚本 step5 报 `FAIL: [change_watch-saturated] expected 1 libtest result line(s) with 1 passed … saw 1 line(s): 0 passed …` 并 **exit 1**。副本已删除。

**本轮补齐的 release suites（同一 Node24 PATH、同一 archive、CfT159 `/usr/bin/chromium`）。**

| 命令（在 archive 根） | 退出 | 实测结果 | 耗时 / UTC wall |
| --- | --- | --- | --- |
| `npm run test:resident`（= `cargo test --release --locked --all-features --test acceptance_strict -- --test-threads=1`） | **0** | **12 passed; 0 failed; 15 ignored; 0 measured; 0 filtered out** | suite 77.62s；02:55:49Z→02:58:33Z（含 release compile） |
| `cargo test --release --locked --manifest-path kernel/Cargo.toml --all-features --test acceptance_wave2 -- --test-threads=1` | **0** | **7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out** | 25.71s；03:00:14Z→03:00:43Z |
| `HRT_TEST_CHANNEL=system-chromium npm run test:browser` | **0** | **15 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out** | 159.64s；03:02:56Z→03:05:37Z |

- `test:resident` 的 15 ignored 正是浏览器用例；`test:browser` 随后把这 15 个 ignored 用例全部跑过，因此 `acceptance_strict` 的 **27 个用例（12 active + 15 ignored）到此全覆盖通过**。`test:browser` 必须用 `HRT_TEST_CHANNEL=system-chromium` 明确选择 `device.channel` 才会在 Linux 上用 CfT 的 `/usr/bin/chromium`；否则默认 `chrome` 会尝试本机未安装的 Google Chrome channel。测试仍由同一 `npm run test:browser` 命令执行。`ring2_first_symbol_precedes_stream_end` 是这 15 个之一（随 `test:browser` 实跑通过，没有另外单独跑 `test:ring2`）。
- **未发现 Linux 产品 bug。** 实际失败仅是本轮我们自己的 Node24 spec-reporter 解析兼容性（已修并由此日志回归验证）和上游新增测试造成的预期数漂移（已审核后更新）。未改产品代码/断言/超时/tests。
- **合并 #337 前的小差异（已在 §13 随 #337 合并后修正）：** 当时代码树实测 12 active + 15 ignored，而旧 `docs/TESTING.md` 表写 11 active cases；开放 PR #337 正在改该文件，当时仅记录。

**剩余边界（不再包括 Node24 / acceptance_strict / acceptance_wave2 / resident / test:browser）：** 仍只有 WSL2 Ubuntu 22.04.5 用户态证据，不是 Debian 真机；Windows 回归未跑；未验证 Edge channel 或 Google Chrome channel（仅实测 system-chromium CfT159）；CI 只对轮前 `ec097335` 成功，本轮新 HEAD 未 push/无 Actions 结果；`npm test` 里 1 个既存 ignored `phase12_microbench_materialize_owned_vs_shared` 仍 non-pass；未纳入的非默认 ignored（如 Windows 受管 host_process 用例）未跑。

## 13 · 合入最新 main 664c5622（#337 channel 选择）后的冲突解决与 Node24 复验

**合并。** 2026-12-30 约 12:20Z，`origin/main` 已到 `664c5622`（相对上次同步 `31a81472` 为 12 commits / 26 files）。此前推送的 `cc68640e` 在 GitHub 显示 `CONFLICTING / DIRTY`。`git merge-tree --write-tree --name-only HEAD origin/main` 唯一内容冲突为 `kernel/src/host/testing.rs`；`browser/adapter.mjs`、`docs/ADAPTER-PROTOCOL.md`、`docs/TESTING.md` 自动合并。手工冲突解决保留两侧行为：

- main #337 新增的 `browser_channel`（将 `HRT_TEST_CHANNEL` 非空值作为 `--channel` 传给 adapter，默认保持 `chrome`）、`browser_note`（只输出 label 化的 engine/channel/product/version）和 `cross_process_browser_channel_and_report_stay_distinct` 单元测试、`args` 可变传 channel；
- 分支 Linux 修复 `crate::adapter::local_file_url(&fixture)` 处理 fixture 路径（身为合法 URL 转义，Windows/Unix 规则由 `kernel/src/adapter/file_url.rs` 及两单测守卫），删除 main 同名冲突区里较简单的私有 `file_url` 拷贝，保留 `local_file_url` 的百分号转义；
- 两侧其余 hunk（main 的 `chrome.rs` channel、desktop 场景/测试、recovery_process 等）均自动合并。手工改动仅此一文件，worktree clean。

**Node24 verify（`2274fb6c` archive，`/opt/node24/bin` PATH，node v24.24.0/npm 11.21.3，`/usr/bin/chromium`=CfT159）。** 首跑在 step8 被守卫按预期停止：脚本预期 npm 1364，实测 **1384 passed / 0 failed / 1 ignored（34 行）**，非测试失败。逐 suite 归因 main 新增 20：`src/lib.rs` 296→297（+1）、`recovery_process` 93→111（+18）、`composable_harness` 7→8（+1）；Node desktop 摘要 11→12（唯一新增是 `canonical Host key names preserve pointer position and release by exact name`，来自 main `2c7a1e5b` / #332，而非 #337）。只更新脚本预期 npm **1364→1384**、desktop **11→12**（不改断言/timeout/tests），记录于 `2274fb6c`。

二跑 **`SCRIPT_EXIT=0`**，无 SKIPPED/FAIL：

- 45 个 libtest 结果行合计 **1423 passed / 0 failed / 1 ignored**（较 r4 1403 的 +20 同因）；`npm test` 34 行 **1384 passed / 1 ignored**；desktop-adapter **12/12**、adapter-launch **2/2**、adapter:linux **60/60**、host-process:linux **7 passed**（6 + 1）；
- 针对被 #337 影响的浏览器通道，`HRT_TEST_CHANNEL=system-chromium` 下的全部 step9 摘要为 0 fail/cancel/skip/todo；`docs/TESTING.md` 的 `npm run test:resident` 行在 #337 中先从 "11 active cases" 改为 "12 process scenarios plus offline checks"，但实测 **13 active = 11 个 w9 process scenarios + 2 个 offline checks**（`chrome_wave2::vision_grid_uses_the_scene_and_bounds_fractional_clip_rounding`、`chrome::ring2_requested_channel_follows_the_final_device_config`），加 15 ignored 共 28。随后 docs-only 提交把该行写实为 "11 process scenarios plus 2 offline checks (13 active cases). Cases that launch a browser are marked ignored"。

**重型 release 套件（同一 `2274fb6c` archive / Node24 / CfT159 / CARGO_TARGET_DIR 缓存）。**

| 命令 | RC | 实测 |
| --- | --- | --- |
| `npm run test:resident`（acceptance_strict release） | 0 | **13 passed; 0 failed; 15 ignored**（77.68s；main #337 后总 28） |
| `cargo test --release --locked --manifest-path kernel/Cargo.toml --all-features --test acceptance_wave2 -- --test-threads=1` | 0 | **7 passed; 0 failed**（25.63s） |
| `HRT_TEST_CHANNEL=system-chromium npm run test:browser` | 0 | **15 passed; 0 failed; 13 filtered out**（161.38s；覆盖全部 15 ignored 浏览器用例） |

**linux-impl 独立复跑（同一 `2274fb6c` archive 重新解包，Node24/CfT159；与上表为两次独立运行）：** `npm run test:resident` exit0，**13 passed / 0 failed / 15 ignored**，77.63s，05:03:01Z→05:05:21Z（新的 `chrome::ring2_requested_channel_follows_the_final_device_config ... ok`）；`acceptance_wave2` exit0，**7 passed / 0 failed / 0 ignored**，25.77s，05:06:52Z→05:07:22Z；`HRT_TEST_CHANNEL=system-chromium npm run test:browser` exit0，**15 passed / 0 failed / 0 ignored / 13 filtered out**，160.42s，05:11:19Z→05:13:58Z。

**补充实跑（#337/#336 影响面，Node24）：** `HRT_TEST_CHANNEL=system-chromium npm run test:ring2` exit0，**1 passed / 0 failed / 27 filtered out**，17.72s，BROWSER 行是 `{"channel":"system-chromium","product":"Chrome/159.0.8154.112","version":"159.0.8154.112"}`；`node --test browser/adapter-scene.test.mjs browser/adapter-capture.test.mjs` exit0，**34/34 passed**，fail/cancel/skip/todo 全 0；`cargo test --locked --all-features --test voice_control -- --test-threads=1`（main #336 的新测试，不在 `npm test` 列表内）exit0，**33 passed / 0 failed / 0 ignored**，2.85s，05:22:59Z→05:23:06Z。没有产品失败；除计数漂移外无新增验证脚本改动。

acceptance_strict 的 13 active + 15 ignored（`test:browser` 独立跑完 15 ignored）共 28 项已全覆盖；Wave2 7 项；ring2 用例随 browser 的 15 项覆盖，并已通过上面的单独 `npm run test:ring2` 复跑。

**Windows 回归抽查（lead）。** 在 `2c42c257`（与 `19a16e35` 代码同一树）上以默认 Windows 工具链执行五组离线门禁：10 条 test result 合计 **103 passed / 0 failed / 0 ignored**，5 组全部 exit0（日志 `r3-linux-windows-gates.log`）。这覆盖 change_watch、trigger_wiring、actions/ring/w7、active_vision/docs/http_image/media 与 audio formal CLI；**未跑** Windows 侧完整浏览器/验收重型套件。

**边界不变**：这是 WSL2 Ubuntu 22.04.5 + 官方 CfT159 + 临时 Node24，不是 Debian 真机/GHA；Edge/默认 Google Chrome 通道、完整 Windows 浏览器/验收套件、真实 CI/GitHub Actions 仍未测；open PR 持续前进时合并性以 GitHub 为准。

## 14 · 合入 main b2f00383 后的计数刷新与最终复验

**合并。** 2026-12-30 约 17:55–18:02 +08，GitHub 再次显示 #248 `CONFLICTING`。`git fetch origin main` 得 `b2f0038359d9ba8...`（相对上次 `664c5622` 的 23 个提交；含 #405 Host summary、#407 audio deadlines、av_decision 示例/research 等）。`merge-tree HEAD origin/main` 唯一冲突 `docs/TESTING.md`；手工解决：采用 main 的 `av_decision` infra 新行（scope 扩为 composable_harness/evaluate_program_routes/compare_context_policies + av_decision；期望含 expired/interrupted audiovisual decisions），并保留分支写实的 resident 行“11 process scenarios plus 2 offline checks (13 active cases). Cases that launch a browser are marked ignored”。其它 `kernel/src/{bin/hr-host.rs,lib.rs,managed.rs}`、`host_process.rs`、`package.json` 等自动合并；提交 `0f6745b5`。

**验证计数。** Node24 (`v24.24.0`/npm11.21.3) + CfT159，首跑原样 verify 在 step8 被脚本按预期停止：预期 npm 34 行 1384，实测 **35 行 1469 passed / 0 failed / 1 ignored**（非测试失败）。逐 suite 对比旧 pass 日志，+85 = `src/lib.rs` 297→330（+33）、`host_llm` 151→152（+1）、`recovery_process` 111→157（+46）、`w5_input` 21→23（+2）、`composable_harness` 8→9（+1）、新 example `av_decision/main.rs` 2 tests；总 result 行 45→46（新 example target）。只将脚本 `npm-test` 预期改为 **35/1469**（提交 `2825802a`；不改断言/timeout/tests）。

二跑 **`SCRIPT_EXIT=0`**，无 SKIPPED/FAIL：46 条 libtest 结果合计 **1508 passed / 0 failed / 1 ignored**；npm-test 35 行 **1469 passed / 1 ignored**；desktop **12/12**、adapter-launch **2/2**、adapter:linux **60/60**、host-process:linux **7 passed**（host_process 6 + recovery_operator_contract 1）。日志 `r4-linux-b2f-verify-pass.log`。

**release 套件（同 archive/Node24/CfT159/target）：** `npm run test:resident` exit0 **13 passed /0 failed/15 ignored**（77.64s）；`acceptance_wave2` release exit0 **7 passed**（25.65s）；`HRT_TEST_CHANNEL=system-chromium npm run test:browser` exit0 **15 passed /0 failed/13 filtered out**（159.68s）。计数与本轮之前相同；main 新 av_decision 未改 resident/wave2/browser 数量。

**边界。** 最终 HEAD `2825802a` 只有文档/脚本注释/一行脚本预期与上轮代码差异；reviewer final-delta PASS 的 `55d7eb4d` 之后新增 main 自动合并与文档解决由 lead 直跑复验（没有另一个 reviewer 复核这次 b2f 合并）；WSL2 Ubuntu 22.04.5 + CfT159 + 临时 Node24 非 Debian/GHA；Edge/Google Chrome 普通通道、完整 Windows 浏览器套件、真实 Actions 仍未测；Windows 五组离线门禁在前一代码树 103 passed。

## 15 · 合入 main 38900760 的最终复验

**合并。** GitHub 再次报告 #248 CONFLICTING；fetch origin/main=`38900760`（相对上次 b2f 10 commits，含 motion_sensor、tracking_continuous、budget/transport/w5/av_decision 新测试及 recovery 场景）。merge-tree 唯一冲突 `docs/TESTING.md`：保留 main 新 `motion_sensor` infra 行与预期，再接分支 resident 精确行 `11 process scenarios plus 2 offline checks (13 active cases)`。`package.json` 等自动合并；merge commit `b9664894`。

**验证。** 首跑 Node24 verify 被预期计数守卫停止：原预期 npm 35行/1469，实测 **37行/1517 passed / 0 failed / 1 ignored**（非失败）。逐 suite +48：lib 330→332（+2）、recovery_process157→169（+12）、transport83→84（+1）、w5_input23→30（+7）、av_decision2→5（+3）、新增 tracking_continuous 22、motion_sensor 1；总结果行 +2。只改脚本预期为 **37/1517**（commit `127680e5`，不改断言/timeout/tests）。

二跑 **`SCRIPT_EXIT=0`**：48 条结果合计 **1556 passed / 0 failed / 1 ignored**；npm-test 37行 **1517 passed / 1 ignored**；desktop 12/12、launch2/2、adapterlinux60/60、host-process7/7；release `test:resident` exit0 **13 passed/15 ignored**、`acceptance_wave2` exit0 **7 passed**、`HRT_TEST_CHANNEL=system-chromium test:browser` exit0 **15 passed/13 filtered**（计数与上一 main 相同）。日志 `r4-linux-389-verify-pass.log`、`evidence/{resident,wave2,browser}.log`。

**边界。** 最终 `127680e5` 只改脚本一行预期（代码树与 b9664894 相同），main 自动合入的 motion_sensor/tracking/budget 代码已由上述 verify/heavy 跑过；这次增量由 lead 直跑，没有另一独立 reviewer（评审停在先前 main 合并）；仍 WSL2 Ubuntu22.04.5+CfT159+临时Node24，非 Debian/GHA；完整 Windows 浏览器/Edge/Google Chrome 通道未重跑。

## 16 · 合入 main dd5610d1 与消除 docs/TESTING 复发冲突

**合并。** GitHub 再次显示 #248 CONFLICTING；`origin/main=dd5610d1`（相对38900760多个上游提交，新增 `duplex_intent` example/infra 与 recovery 等）。merge-tree 唯一冲突仍是 `docs/TESTING.md`。此前 `7128295d` 的本分支版本在 resident/test:infra 行加精确说明，但 main 每个 infra PR 都改邻接两行，导致反复冲突。本次采纳**上游原文**的两个冲突行（`test:infra` 新增 duplex_intent、`test:resident` 上游 “11 process scenarios plus offline checks”），不再自定义这两行；分支的 Linux 三段（adapter-launch/test:adapter:linux/test:host-process:linux）在下方自动合并保留。这样该 hunk 与 main 完全一致，后续 main 更新 infra 行不应再产生文本冲突。

**计数刷新/验证。** 首跑 Node24 verify 被预期守卫停止：原预期 npm 37行/1517，实测 **38行/1529 passed / 0 failed / 1 ignored**（非失败）。逐suite +12：`recovery_process` 169→175（+6），新 example `duplex_intent/main.rs` 6、新增一条 result 行。只改脚本预期为 **38/1529**（commit `75051402`，不改断言/timeout/tests）。

二跑 **`SCRIPT_EXIT=0`**：49 条结果合计 **1568 passed / 0 failed / 1 ignored**；npm 38行 **1529 passed / 1 ignored**；desktop 12/12、launch2/2、adapterlinux60/60、host-process7/7；release `test:resident` exit0 **13 passed /15 ignored**（77.92s）、`acceptance_wave2` exit0 **7 passed**（25.54s）、`HRT_TEST_CHANNEL=system-chromium test:browser` exit0 **15 passed /13 filtered**。日志 `r4-linux-dd56-verify-pass.log`、`evidence/{resident,wave2,browser}.log`。

**边界。** 最终 HEAD `75051402`（代码与merge`7128295d`相同，仅脚本一行预期差异）；final reviewer PASS仅到先前55d7eb4d/main664c5622；之后 main 389/dd56 的自动合并与验证由 lead 直跑，没有另一独立 reviewer。仍 WSL2 Ubuntu22.04.5 + CfT159 + 临时 Node24，不是 Debian/GHA；Edge/默认 Google Chrome/完整 Windows 浏览器套件未测。对 residents 的精确描述（实测13 active=11 process+2 offline checks）仍保留在本报告 §13；`docs/TESTING.md` 采用上游简写以避免冲突。
