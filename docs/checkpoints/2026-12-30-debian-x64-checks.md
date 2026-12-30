# Debian x86-64 全目标检查与特性验证

本次为 [#481](https://github.com/s772Au/HyperReactor/issues/481) 补测两件事。一是在团队的 [Windows ARM64 参考提交](https://github.com/s772Au/HyperReactor/blob/2884f165cd055845b89a414b0efa7ee6edafa6e8/docs/architecture/BASELINE.md) 上运行相同的特性组合。二是在 Linux 可完成全目标检查的 [#248](https://github.com/s772Au/HyperReactor/pull/248) 上量出只更新时间戳的代价。两组数据均来自本机 Debian，没有把两次提交当作同一套源码比较。

沿用 [构建和测试成本记录](2026-12-30-debian-x64-builds.md) 的环境及计量方式。Debian 13、Linux 6.18.64、x86_64-unknown-linux-gnu、Rust 和 Cargo 1.101.0，2 个 Cargo 作业，容器上限 4 CPU 和 16 GiB。两次提交和原始 `1cdec06` 的 `kernel/Cargo.lock` SHA-256 均为 `80af883fb579228b251c1fa5112445fc9355daead991a6a262aa314544051448`。全程离线，缓存依赖，按次串行运行。冷启动使用空目标目录，保留系统页缓存。墙钟包括 Cargo 启动，CPU 秒数和最大单进程 RSS 来自 Linux `wait4`，目标目录取每次退出后的 `du -sk`，未测磁盘峰值。

## 参考提交的 Linux 结果

`42158a9acd06fde15db050d1594824922a991d4d` 原样检出，开始时剩余磁盘约 1.99 GiB。所有行按顺序复用一个独立目录，`CARGO_INCREMENTAL=0`，仅首行为空目录。只对齐提交和指令范围。编译器、处理器、并行度、操作系统不同，未做跨平台性能排名。

| 操作 | 墙钟 s | 用户 / 内核 s | RSS MiB | 目标 MiB | 退出码和结果 |
| --- | ---: | ---: | ---: | ---: | --- |
| 全特性、全目标 | 44.9898 | 73.80 / 14.96 | 1331.1 | 89.8 | 101，`trigger_wiring`，缺少 `retarget_program` |
| 最小库 | 26.3033 | 23.39 / 4.18 | 1084.9 | 115.3 | 0 |
| 仅 `browser-host`、全目标 | 26.0037 | 39.94 / 6.88 | 1288.0 | 129.6 | 101，`contract_slots`，缺少 `bound_triggers` 等方法 |
| 仅 `sqlite`、全目标 | 21.0906 | 36.54 / 5.37 | 1260.8 | 143.7 | 101，`trigger_wiring`，缺少 `retarget_program` |
| 仅 `ureq`、全目标 | 17.9520 | 32.32 / 3.38 | 1171.1 | 157.0 | 101，`w5_input` 无法解析 `base64` |
| 5 个测试二进制，只编译 | 68.9826 | 120.29 / 17.65 | 1816.4 | 750.8 | 0，生成 5 个可执行文件 |
| `regress_emission_time` | 0.0576 | 0.03 / 0.02 | 32.1 | 750.8 | 0，2 项通过 |
| `contract_doc` | 0.0967 | 0.07 / 0.03 | 32.3 | 750.9 | 0，4 项通过 |

前五行使用 `cargo check`，未加 `--keep-going`，列出实际遇到的首批错误。全特性冷检查没有成功，因而没有在该提交上报告成功的热检查或时间戳重查。后来的 `e1697f7` 已增加 `base64` 测试依赖，表中的 `ureq` 错误仅属于上述提交。后两项运行均为零失败、零忽略，Cargo 没有重新编译任何单元。

在该提交的干净临时工作树内逐条运行下列指令。前五条中的预期失败已在表中列明。

```bash
export CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 CARGO_NET_OFFLINE=true
out=$(mktemp -d)
export CARGO_TARGET_DIR="$out/target" CARGO_BUILD_BUILD_DIR="$out/target"
common=(--locked --offline --manifest-path kernel/Cargo.toml --timings)
cargo check "${common[@]}" --all-features --all-targets
cargo check "${common[@]}" --no-default-features --lib
cargo check "${common[@]}" --no-default-features --features browser-host --all-targets
cargo check "${common[@]}" --no-default-features --features sqlite --all-targets
cargo check "${common[@]}" --no-default-features --features ureq --all-targets
cargo test "${common[@]}" --all-features --no-run --lib --test kernel_contract --test contract_doc --test regress_emission_time --test ring_autonomy
cargo test "${common[@]}" --all-features --test regress_emission_time -- --test-threads=2
cargo test "${common[@]}" --all-features --test contract_doc -- --test-threads=2
```

## 固定 #248 上的时间戳重查

`d5e6e007f66ada088136e8869dfd9d43893c8b8a` 原样导出。每组从空目录开始，增量开、关两组开始时可用磁盘分别为 1.93、1.45 GiB。每组先冷检查，立即无改动重跑，再用 `os.utime` 仅更新临时副本中 `kernel/src/lib.rs` 的时间戳，最后无改动复查。这里没有改动文件字节。另见前文链接中的 `build` 实验，那里实际追加了源文件注释。

| 增量 | 阶段 | 墙钟 s | 用户 / 内核 s | RSS MiB | 目标 MiB | Cargo 单元 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 开 | `clean` | 68.5914 | 110.59 / 23.29 | 1372.6 | 687.9 | 290 |
| 开 | `unchanged` | 0.1133 | 0.07 / 0.04 | 36.5 | 688.0 | 0 |
| 开 | `lib-touch` | 13.6984 | 16.68 / 9.94 | 818.9 | 687.0 | 204 |
| 开 | `post-touch` | 0.1132 | 0.09 / 0.02 | 36.1 | 687.1 | 0 |
| 关 | `clean` | 59.6439 | 96.73 / 20.65 | 1331.6 | 93.1 | 290 |
| 关 | `unchanged` | 0.1117 | 0.08 / 0.03 | 36.3 | 93.2 | 0 |
| 关 | `lib-touch` | 43.1147 | 69.01 / 14.17 | 1332.5 | 93.4 | 204 |
| 关 | `post-touch` | 0.1129 | 0.07 / 0.04 | 36.5 | 93.5 | 0 |

全部八次成功。两次时间戳重查的 204 个单元完全相同，均属于 `hyperreactor-kernel`，其中 170 个标为 `check-test`，34 个标为 `check`。其余 86 个冷检查单元没有重新编译。开启增量后，库的普通检查和测试检查在起始约 0.07 秒并发开始，分别耗时 6.56 秒和 6.98 秒。其余单元最早在 6.63 秒开始。关闭增量时对应三项为 20.68、18.78 和 20.74 秒。

本次开启增量后时间戳重查少用 29.42 秒，冷检查多用 8.95 秒，冷检查结束时的目标目录约为关闭时的 7.39 倍。每个条件仅测一次。后续如对比模块拆分，建议同时观察首批库检查的完成时间、需要重查的单元数和磁盘占用。仅据这组样本无法预测拆分收益。

从包含上述提交对象和[测量脚本](../../scripts/linux_build_profile.py)的本地仓库运行。两个 HTML 输出目录须事先不存在。脚本在首个失败阶段退出，报告写到标准错误，逐阶段 JSON 写到标准输出。

```bash
rev=d5e6e007f66ada088136e8869dfd9d43893c8b8a
python3 scripts/test_linux_build_profile.py
python3 scripts/linux_build_profile.py check-touch --commit "$rev" --jobs 2 --incremental 1 --timings-dir touch-on
python3 scripts/linux_build_profile.py check-touch --commit "$rev" --jobs 2 --incremental 0 --timings-dir touch-off
```
