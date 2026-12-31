# Debian x86-64 特性矩阵复核

[团队的特性矩阵](https://github.com/s772Au/HyperReactor/blob/343233cb674d3a145afecb96884d78c3d66c20aa/docs/architecture/FEATURE-MATRIX.md) 在 Windows 11 ARM64 的 `312bc69` 上记录了七种配置。本机使用 Debian 13 x86-64，临时组合 `2884f165cd055845b89a414b0efa7ee6edafa6e8` 和 #248 的 `d5e6e007f66ada088136e8869dfd9d43893c8b8a`，生成树 `d20d5fe10fb6fda8e577cba81c2bd712ac5c424d`。保留两端各自的提交和平台，比较哪些目标成功或失败。这里没有调整支持范围、门禁或编译条件。

## 全目标和库检查

使用[同一工作树的复现方法](2026-12-30-debian-x64-integration.md)，在应用 #248 之后停下，保留原版验证脚本，未叠加 #578。Rust 和 Cargo 1.101.0，2 个作业，4 CPU 与 16 GiB 容器限制，仓库 dev 配置，关闭增量编译，使用已缓存的锁定依赖。Cargo 构建目录和目标目录相同。以下各行顺次复用该目录，只有第一行是空目录。记录完整命令的单调墙钟、`wait4` 用户和内核 CPU 秒数、最大单进程 RSS 和命令结束时 `du -sk` 的目录占用。单位数来自 Cargo 时间报告。

| 配置 | 墙钟 s | 用户 / 内核 s | RSS MiB | 目标 MiB | 编译单元 | 退出码 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 全特性、全目标 | 63.3993 | 104.50 / 20.76 | 1337.3 | 93.6 | 304 | 0 |
| 仅 browser-host、全目标 | 52.0424 | 81.08 / 16.00 | 1294.2 | 127.8 | 226 | 0 |
| 仅 sqlite、全目标 | 43.2994 | 72.26 / 13.26 | 1264.3 | 146.9 | 215 | 0 |
| 仅 ureq、全目标 | 40.7657 | 68.00 / 12.51 | 1177.0 | 166.2 | 212 | 101 |
| 无默认特性、全目标 | 38.1131 | 62.44 / 12.85 | 1162.7 | 185.4 | 211 | 101 |
| 无默认特性、仅库 | 0.0382 | 0.03 / 0.01 | 28.1 | 185.4 | 0 | 0 |
| 默认特性、全目标 | 0.1149 | 0.08 / 0.03 | 36.6 | 185.5 | 0 | 0 |

两种失败配置都没有启用 SQLite。二者和团队记录的 10 个失败集成测试目标逐名一致。本机各有 477 条编译诊断，集中在归档、历史接口及 SQLite 依赖。一个接口缺失可引出多条诊断。库和 `hr-host` 没有失败条目。最小库和默认特性的检查都复用了已有编译产物，不能将它们的耗时作为冷检查成本。

| 失败目标 | 仅 ureq 诊断数 | 无默认特性诊断数 |
| --- | ---: | ---: |
| `fix_concurrent_model_rounds_r2` | 36 | 36 |
| `goal_contract` | 27 | 27 |
| `goals_cli` | 1 | 1 |
| `provenance_query` | 17 | 17 |
| `recovery_hrhost` | 1 | 1 |
| `recovery_macro_workflow` | 135 | 135 |
| `recovery_operator_contract` | 1 | 1 |
| `recovery_process` | 255 | 255 |
| `recovery_scripted` | 3 | 3 |
| `trigger_wiring` | 1 | 1 |

## 关闭特性后启用的用例

这些用例在全特性配置下不会运行。前两项只启用 `sqlite`，检查没有 JPEG 编码器时的中止行为和合成 BGRA 帧。后两项关闭所有默认特性，检查无存储时持久预算与命令行的拒绝结果。使用内存设备、预设模型响应和测试二进制，不启动真实浏览器或模型。用例逐项过滤并核对名称，结果列依次为通过、失败、忽略和过滤数。

| 目标 | 墙钟 s | 用户 / 内核 s | RSS MiB | 目标 MiB | 编译单元 | 结果 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `active_vision` | 43.3263 | 48.29 / 9.03 | 1769.2 | 509.2 | 19 | 1 / 0 / 0 / 9 |
| `candidate_source` | 1.5028 | 1.75 / 0.36 | 325.5 | 570.2 | 1 | 1 / 0 / 0 / 53 |
| `boost_ttl` | 34.7122 | 39.51 / 5.52 | 1609.7 | 827.3 | 3 | 1 / 0 / 0 / 18 |
| `host_process` | 0.9361 | 1.10 / 0.24 | 247.7 | 860.9 | 1 | 1 / 0 / 0 / 26 |

## 复现

在上述临时工作树中使用 Bash 逐条执行。两项预期返回 101 的命令后仍需继续核对其余行。每次命令结束后单独保留对应计时报告和日志。

```bash
test "$(git write-tree)" = d20d5fe10fb6fda8e577cba81c2bd712ac5c424d || exit 2
git diff --quiet || exit 2
out=$(mktemp -d)
export CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0
export CARGO_TARGET_DIR="$out/target" CARGO_BUILD_BUILD_DIR="$out/target"
export TMPDIR="$out"
common=(--locked --offline --manifest-path kernel/Cargo.toml --timings)
cargo check "${common[@]}" --keep-going --all-features --all-targets
cargo check "${common[@]}" --keep-going --no-default-features --features browser-host --all-targets
cargo check "${common[@]}" --keep-going --no-default-features --features sqlite --all-targets
cargo check "${common[@]}" --keep-going --no-default-features --features ureq --all-targets
cargo check "${common[@]}" --keep-going --no-default-features --all-targets
cargo check "${common[@]}" --keep-going --no-default-features --lib
cargo check "${common[@]}" --keep-going --all-targets
cargo test "${common[@]}" --no-default-features --features sqlite --test active_vision -- --exact an_accepted_view_without_a_jpeg_encoder_aborts_instead_of_sending_a_substitute --test-threads=1
cargo test "${common[@]}" --no-default-features --features sqlite --test candidate_source -- --exact embedded_vision_requests_raw_and_publishes_exact_bgra_pixels --test-threads=1
cargo test "${common[@]}" --no-default-features --test boost_ttl -- --exact durable_budget_recovery_is_refused_without_archive_support --test-threads=1
cargo test "${common[@]}" --no-default-features --test host_process -- --exact standalone_operator_commands_refuse_storage_without_echoing_arguments --test-threads=1
```
