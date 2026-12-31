# Debian x86-64 验证记录与 npm 适配补丁

本次核对 [#248](https://github.com/s772Au/HyperReactor/pull/248) 和 [#578](https://github.com/s772Au/HyperReactor/pull/578) 的 Linux 用户态检查。请按下表的源码和 npm 命令选择一份补丁。两份补丁不能叠加。直接使用固定的 #248 分支时保留它原来的预期。

| 源码 | 配套补丁 | 影响 |
| --- | --- | --- |
| `2884f16` 加 #248 | [pr248-main-npm.patch](patches/pr248-main-npm.patch) | 只校准验证脚本的两行 npm 结果计数，含 #616 |
| `306fd53` 加 #248 和 #578 的内核改动 | [pr248-578-npm.patch](patches/pr248-578-npm.patch) | 保留两个 Linux 命令，引入 #578 的 `test:adapter`、`test:platform` 和执行顺序，校准该组合的计数 |

## 固定输入

| 对象 | 提交 |
| --- | --- |
| #248 | `d5e6e007f66ada088136e8869dfd9d43893c8b8a` |
| #578 | `b4a04b82d19d9fecf56a7011c2ec2f8b9b44b897` |
| 较早的 main | `478ed3b6fb771e61a2c0752463d5e732f81cb9f7` |
| #616 以前的 main | `bcbe62289d2de2efa1687a972b30c671c039442f` |
| 只加 #248 的 main | `2884f165cd055845b89a414b0efa7ee6edafa6e8` |
| 整合检查的 main | `306fd5352e0d2e04deae7620bf1b54a588c74a7d` |
| 验证日志的附加检查 | `ac6acc04d6f749a2eb2833ac8be4403f6f29dab8` |
| 单独测试的 Linux 资源采样 | `e74f3d0bb244ce3a9b658dd8c570b0f8ce0afaa1` |

#248 的完整差异可直接应用到这四个 main 提交。#578 的完整差异在四个基线上都无法直接应用到 `docs/ci/BASELINE.md`、`scripts/ci/README.md` 和 `scripts/ci/clippy-baseline.json`。先加入 #248 后，`package.json` 也有重叠。这里保留主线的 CI 配置和质量基线，只验证选定的源码和命令。以下组合均为本地临时 Git 树，没有合并提交。

## 五份独立的 npm 日志

| 运行时源码 | 结果行数 | Rust 通过 / 失败 / 忽略 | Node 通过 / 跳过 | npm ci / npm test 秒 |
| --- | ---: | ---: | ---: | ---: |
| #248 加日志检查，树 `88add39fa67b7bd12e3c938b39168269809ce5f4` | 38 | 1529 / 0 / 1 | 12 / 0 | 复用既有日志 |
| `478ed3b` 加 #248，树 `24ebd2b4730336742c4df0a671a94a6b5a1f124f` | 37 | 1557 / 0 / 1 | 13 / 0 | 0.7352 / 207.7513 |
| `bcbe622` 加 #248，树 `bc354d3e852e07e6cc209e3c0d0aeca777666965` | 37 | 1559 / 0 / 1 | 13 / 0 | 0.8257 / 214.3412 |
| `2884f16` 加 #248，树 `d20d5fe10fb6fda8e577cba81c2bd712ac5c424d` | 37 | 1561 / 0 / 1 | 13 / 0 | 0.7955 / 224.8381 |
| `306fd53` 加 #248、#578 的五个内核和测试文件、下述 npm 命令，树 `6f088d01f1971c3145d5e2c1a241122d2f2dc02e` | 41 | 1606 / 0 / 1 | 13 / 0 | 0.8182 / 238.1829 |

五次均只有 `host::assembly::tests::phase12_microbench_materialize_owned_vs_shared` 忽略。#545 从 infra 移除了 host 中已经执行的 `host_recovery`。#607 和 #616 分别给 `compare_context_policies` 和 `motion_sensor` 新增 2 个用例。后三行分别通过 host 1081、operator 12、recovery 4 项，另有 13 项 Node 合成桌面测试。infra 依次通过 462、464、462 项。桌面演示的三个场景均完成，取消场景释放了 Shift 和鼠标左键。

`bcbe622` 加 #248 的 npm 测试使用用户态 262.09 秒、内核态 46.56 秒，最大单进程 RSS 为 1730.4 MiB，结束时目标目录为 1414.0 MiB。[该版补丁](https://github.com/s772Au/HyperReactor/blob/89b8b3569f5b8e588a7ecb946cc2d6fcf823e9ee/docs/checkpoints/patches/pr248-main-npm.patch) 对应树 `3b69f4978b176dc88b5b37f83a30dba8764540e5`。

`2884f16` 加 #248 的 npm 测试使用用户态 272.14 秒、内核态 50.28 秒，最大单进程 RSS 为 1730.7 MiB，结束时目标目录为 1414.1 MiB。逐目标比对第三行和第四行的测试名及状态，#613 改动的 `boost_ttl` 和 `trigger_wiring` 仍分别通过 20 和 55 项。仅 `motion_sensor` 从 1 项增至 3 项。应用两行计数补丁得到树 `38a97750ee8596f88f66b5cb1128c4dc05630004`。补丁已验证正反向应用。原校验器及 `ac6acc0` 的附加检查均接受第四行完整日志，拒绝其余四行的日志和一份在 infra 编译时中止的日志。

最后一行额外通过 adapter 21 和 platform 26 项。该行的 CPU 为用户态 252.08 秒、内核态 51.18 秒，最大单进程 RSS 为 1736.3 MiB，结束时目标目录为 1482.0 MiB。这个组合早于 #616，不能将其计数移用到包含 #616 的树。

将计数写入校验脚本后得到树 `19c1d577f0a6328b8bbb2a6ac8c6b755a120a37d`。它与最后一行实跑树仅相差校验脚本中的两行计数。补丁已验证正反向应用，`package.json` 与实跑文件逐字节相同。原校验器及 `ac6acc0` 的附加检查均接受最后一行日志，拒绝前两份日志及一份在 infra 编译时中止的日志。未把不同基线的日志拼接成测试结果。

## 编译和专项测试

同一份 `2884f16` 加 #248 的实跑树另有[七种特性配置和四个条件测试的记录](2026-12-31-debian-x64-features.md)。其中不启用 SQLite 的两种全目标检查各有 10 个集成测试目标编译失败。

- `2884f16` 加 #248 的实跑树 `d20d5fe` 全特性全目标冷检查用时 63.3993 秒，304 个单元全部通过。随后在 `343233cb674d3a145afecb96884d78c3d66c20aa` 的临时索引复核 #248 和两行补丁，得到树 `faf5e8922abe78e905ad63ed2f170ecce958f9fd`，反向应用也通过。相对 `38a9775` 仅增加四个架构文档，未在该树重复运行 npm。
- `478ed3b` 的全特性全目标检查耗时 57.5600 秒并以 101 退出。`contract_slots`、`trigger_wiring` 和 `managed_lifecycle` 各有 17、2、1 个错误。只加 #248 后冷检查 59.3175 秒，立即重跑 0.2727 秒，均成功。Cargo 计时报告分别含 304 和 0 个编译单元。
- 原样 #578 的 `scripts/ci/tests/test_platform_matrix.py` 通过 7 项。`integration-linux` 只选 `ipc-adapter,platform-contracts`，通过 21 和 26 项，失败与忽略均为 0。门禁用时 88.99 秒，记录的工作树干净。夹具覆盖 Node 设备关闭、辅助进程回收、特殊路径下的 SQLite 重开、等待和取消。
- `306fd53` 加 #248 和采样改动，树 `c6c7e4d673b5ed54c6081a35b400d803dadff143`。全目标检查 61.1556 秒成功。`compare_context_policies` 示例 5 项通过。`integration-linux` 的 `linux-managed-hash`、`linux-w7-frames`、`linux-local-page-url`、`linux-w0-shutdown` 分别通过 1、3、1、8 项。文件 URL 由本地回声适配器检查。该树未加 #578 的 Unix 进程组改动。
- 在树 `19c1d57` 上另外应用 #578 附带的 `pr248-w0-descendant-snapshot.patch` 后，树 `7887927be6f9a92f32ad3f4bd6ad8995893e4a20` 的 305 个编译单元通过全目标检查，用时 59.6406 秒。该版 W0 夹具会遍历系统进程表，本轮只编译，未运行。上面的 8 项 W0 结果只属于 #248 的原有进程组方案。

## 复现和范围

Debian 13，Linux 6.18.64，x86_64-unknown-linux-gnu，Rust 和 Cargo 1.101.0，GCC 14.2，Python 3.12.14，Node 24.22.3，npm 11.19.1。容器配额 4 CPU、16 GiB 内存，依赖已缓存，锁文件保持原样。每个冷启动使用新的空目标目录。命令耗时为单次单调时钟观测，CPU 和 RSS 来自 Linux `wait4`，目录占用由 `du -sk` 统计。没有足够样本估计分位数。

在包含上述 Git 对象和两份配套补丁的本地仓库中运行。以下步骤默认复现第四行的 npm 命令。如需复现第五行，在新的 Bash 会话先设 `scenario=matrix`。该选项只取 #578 的 `kernel/` 差异，配套补丁解决两个 npm 清单的重叠。

```bash
set -euo pipefail
root=$(git rev-parse --show-toplevel)
linux=d5e6e007f66ada088136e8869dfd9d43893c8b8a
matrix=b4a04b82d19d9fecf56a7011c2ec2f8b9b44b897
scenario=${scenario:-linux}
case "$scenario" in
  linux)
    base=2884f165cd055845b89a414b0efa7ee6edafa6e8
    patch="$root/docs/checkpoints/patches/pr248-main-npm.patch"
    expected=38a97750ee8596f88f66b5cb1128c4dc05630004 ;;
  matrix)
    base=306fd5352e0d2e04deae7620bf1b54a588c74a7d
    patch="$root/docs/checkpoints/patches/pr248-578-npm.patch"
    expected=19c1d577f0a6328b8bbb2a6ac8c6b755a120a37d ;;
  *) echo "Choose linux or matrix" >&2; exit 2 ;;
esac
out=$(mktemp -d)
git worktree add --detach "$out/src" "$base"
cd "$out/src"
git diff --binary "$base...$linux" | git apply --index
if [[ $scenario == matrix ]]; then
  git diff --binary "$base...$matrix" -- kernel/ | git apply --index
fi
git apply --check --index "$patch"
git apply --index "$patch"
test "$(git write-tree)" = "$expected"
export CARGO_NET_OFFLINE=true CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
export CARGO_TARGET_DIR="$out/npm-target" CARGO_BUILD_BUILD_DIR="$out/npm-target"
export npm_config_offline=true npm_config_fund=false npm_config_audit=false
npm ci
CARGO_PROFILE_DEV_DEBUG=0 npm test 2>&1 | tee "$out/npm.log"
```

全目标检查单独用新的空目标目录和仓库的 dev 配置执行 `cargo check --locked --offline --all-features --all-targets --manifest-path kernel/Cargo.toml --keep-going --timings`。未运行浏览器、真实设备、外部模型或真实账号。#248、#578 和 #597 的 Core checks 分别为 [#248](https://github.com/s772Au/HyperReactor/actions/runs/52748282075)、[#578](https://github.com/s772Au/HyperReactor/actions/runs/52834498382)、[#597](https://github.com/s772Au/HyperReactor/actions/runs/52855149886)，均使用 `windows-latest`。本文没有在 Ubuntu Actions、WSL2、Windows 实机或 ARM 上执行这些临时组合。
