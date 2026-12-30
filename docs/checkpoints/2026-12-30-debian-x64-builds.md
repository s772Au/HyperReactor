# Debian x86-64 构建与测试成本

[Issue #481](https://github.com/s772Au/HyperReactor/issues/481) 提出在同一提交上区分编译、重编译和测试执行成本。以下各项测量的源码均为 `1cdec06b876570e4f2e3e31ef3594b4859ad9a7b`，未叠加 #248 或后续主线。开发者可据此判断改动库入口和二进制入口各需等待多久。测试和默认配置保持原样。

另有[参考提交的特性验证与 #248 全目标检查](2026-12-30-debian-x64-checks.md)，记录只更新库入口时间戳前后的编译单元数、耗时和磁盘占用。

## 环境和方法

- Debian 13，Linux 6.18.64 x86_64，Intel Xeon Platinum 8573C，5 个可见逻辑 CPU，cgroup 配额 4 CPU 和 16 GiB 内存。续测前可用磁盘约 2.4 GiB，旧构建开始时的剩余磁盘未记录。
- `x86_64-unknown-linux-gnu`，rustc 1.101.0 (`4fe83d837`)，Cargo 1.101.0 (`6b5fa4792`)，GCC 14.2.0，GNU ld 2.44，glibc 2.41，Python 3.12.14，Node 24.22.3，npm 11.19.1。
- 下表的 Cargo 命令使用仓库 dev/test 配置、2 个并行作业、`--locked --offline --all-features --timings`。依赖已缓存，`kernel/Cargo.lock` 的 SHA-256 为 `80af883fb579228b251c1fa5112445fc9355daead991a6a262aa314544051448`。不清除操作系统页缓存。冷启动只指空的 Cargo 目标目录。
- 每一行是一次实测，样本量不足以估计分位数或方差。墙钟由 `time.monotonic()` 计整个 Cargo 命令。Git 导出、编辑、目录统计及复制 HTML 均在计时区间外。Linux `wait4` 返回用户态和内核态 CPU 秒数，以及命令及已回收子进程中最大的单进程 RSS。它没有测量所有并发进程的瞬时内存总和。目标目录为命令结束后 `du -sk` 的已分配空间，包括 Cargo 计时报告，未采样磁盘峰值。

## 结果

| 命令及阶段 | 增量编译 | 墙钟 s | 用户 / 内核 s | RSS MiB | 目标 MiB | 结果 |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| hr-host 冷构建 | 开 | 63.8520 | 76.64 / 15.55 | 1840.0 | 872.4 | 成功 |
| 无改动重建 | 开 | 0.0496 | 0.02 / 0.03 | 31.6 | 872.5 | 成功 |
| 只改二进制入口 | 开 | 0.5739 | 0.57 / 0.34 | 391.2 | 871.8 | 成功 |
| 再只改库入口 | 开 | 7.6296 | 5.77 / 2.10 | 1252.4 | 856.8 | 成功 |
| hr-host 冷构建 | 关 | 55.6650 | 70.01 / 13.52 | 1817.6 | 396.8 | 成功 |
| 无改动重建 | 关 | 0.0517 | 0.02 / 0.03 | 32.1 | 396.8 | 成功 |
| 只改二进制入口 | 关 | 1.6708 | 1.93 / 0.51 | 383.2 | 397.3 | 成功 |
| 再只改库入口 | 关 | 39.3456 | 44.77 / 6.36 | 1800.4 | 396.9 | 成功 |
| 全目标 check 冷启动 | 关 | 61.8457 | 91.48 / 29.26 | 1330.1 | 93.2 | 退出 101 |
| 库测试冷启动 | 关 | 56.1808 | 70.46 / 13.53 | 1907.9 | 214.4 | 331 通过、1 忽略 |
| 库测试无改动重跑 | 关 | 1.8385 | 2.10 / 0.39 | 163.6 | 214.4 | 331 通过、1 忽略 |
| 四个集成测试目标只编译 | 关 | 58.3042 | 76.30 / 13.97 | 1826.0 | 559.5 | 成功 |
| 上述目标执行一次 | 关 | 0.4724 | 1.30 / 0.22 | 37.3 | 559.5 | 42 通过、0 忽略 |

两组构建都在同一组内依次复用目标目录。先在临时导出的 `kernel/src/bin/hr-host.rs` 末尾追加一行无语义注释，再保留该注释并只对 `kernel/src/lib.rs` 做同样的编辑。Cargo 报告的编译单元数依次是 88、0、1、2。增量开启的冷构建中，内核库单元用时 43.15 秒，其中前端 30.17 秒、代码生成 12.98 秒。改库后该单元降至 6.78 秒，随后 hr-host 为 0.78 秒。评估模块边界时，建议对照相同的入口编辑和库编辑，另计冷构建的空间成本。注释编辑无法代表 API 改动或并发工作负载。

`check --all-targets --keep-going` 的失败来自三个测试目标。缺少 Linux 下的 `retarget_program` 等方法，`contract_slots` 有 17 个错误，`trigger_wiring` 有 2 个。`managed_lifecycle` 导入未启用的 `managed` 模块，另有 1 个错误。脚本保留失败状态并停止，未在这个失败的基线上做热检查。库测试保留原有的 1 个忽略项（Phase12 微基准）。四个集成目标依次为 `contract_doc` 4、`contract_tg` 10、`regress_emission_time` 2 和 `ring_autonomy` 26。

## 套件和特性

另用同一提交的独立工作树执行 `npm ci` 后运行 `npm test`。设定 `CARGO_NET_OFFLINE=true`、`npm_config_offline=true`，禁用 npm 审计与资助提示。npm 套件使用另一份空目标目录，`CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0`。为控制磁盘使用，只有本组去掉了行号调试信息。安装与测试耗时分列。下表最后三行是原命令停止后独立执行的补测，复用同一目录。

| 命令 | 墙钟 s | 用户 / 内核 s | RSS MiB | 目标 MiB | 结果 |
| --- | ---: | ---: | ---: | ---: | --- |
| npm ci | 0.6092 | 0.48 / 0.21 | 89.6 | 0.0 | 1 个锁定依赖 |
| npm test | 146.6155 | 207.88 / 32.49 | 1720.0 | 956.5 | 退出 101，host 15 组共 1057 通过、1 忽略，infra 编译遇到上述 2 个 trigger_wiring 错误 |
| npm run test:operator | 19.0770 | 1.61 / 1.11 | 289.2 | 989.9 | 12 通过 |
| npm run test:recovery | 1.8474 | 1.38 / 0.86 | 289.5 | 1023.2 | 4 通过 |
| npm run test:desktop | 1.0234 | 0.76 / 0.51 | 283.3 | 1055.7 | 13 个 Node 测试通过，模拟桌面两个场景成功 |

特性检查使用第三个空目标目录，按下表顺序复用编译产物。公共命令为 `cargo check --locked --offline --manifest-path kernel/Cargo.toml --timings`，`CARGO_INCREMENTAL=0`，2 个作业。后两行包含特性切换的代价。

| 追加参数 | 墙钟 s | 用户 / 内核 s | RSS MiB | 目标 MiB | 结果 |
| --- | ---: | ---: | ---: | ---: | --- |
| 默认 | 32.9344 | 40.17 / 7.74 | 1234.5 | 85.7 | 成功 |
| `--no-default-features --lib` | 19.0874 | 17.56 / 2.35 | 1085.2 | 111.2 | 成功 |
| `--no-default-features --all-targets --keep-going` | 25.4681 | 43.43 / 6.63 | 1155.4 | 119.4 | 退出 101，15 个目标失败 |

无默认特性的全目标检查还包含 `w6_r2_bench` 缺少入口、多组测试引用未启用的归档和历史接口等基线错误。本次未调整特性或测试门槛。未运行浏览器、真实设备、远程供应商或额外的 Windows、ARM、WSL2、Ubuntu CI 任务。这里的记录只适用于上述 Debian 环境和提交。

## 复现

在包含该提交和脚本的本地仓库中运行。需要 Linux、Python 3.12+、Git、GNU du 和已缓存锁定依赖的 Rust 工具链。请使用受信任的提交，并保持 Cargo 编译器、编译参数和缓存包装器设置一致。以下各命令独立执行，最后一个在此提交上预期返回 101。

```sh
rev=1cdec06b876570e4f2e3e31ef3594b4859ad9a7b
python3 scripts/test_linux_build_profile.py
python3 scripts/linux_build_profile.py build --commit "$rev" --timings-dir build-on
python3 scripts/linux_build_profile.py build --commit "$rev" --incremental 0 --timings-dir build-off
RUST_TEST_THREADS=2 python3 scripts/linux_build_profile.py lib --commit "$rev"
python3 scripts/linux_build_profile.py test --commit "$rev"
python3 scripts/linux_build_profile.py check --commit "$rev"
```

脚本默认解析 HEAD，用 `git archive` 导出一次，在临时目录中隔离 Cargo 最终与中间产物。每阶段的 JSON 行写到标准输出，编译诊断和测试明细写到标准错误。可选的 HTML 输出目录必须尚不存在。退出时回收临时目录，失败或中断的阶段不会复制上一阶段的报告。
