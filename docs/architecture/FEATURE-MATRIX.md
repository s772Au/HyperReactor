# Feature 组合矩阵实测证据（D-02 输入草案）

状态：2026-12-31 草案，作为协作 Issue [#493](https://github.com/s772Au/HyperReactor/issues/493) 中 D-02（受支持 feature 组合与 `CONFIG.md`/`TESTING.md` 矛盾）的讨论输入，**不是已生效的支持矩阵，也不是对任何 feature 组合的支持承诺**。在维护者明确 D-02 前，本文件不改变 Cargo features、构建默认值、CI、`package.json`、文档支持声明或任何生产/测试代码；文中的“通过/失败”只是指定提交、平台与命令下的实测结果，不能外推为“受支持”。

输入与基线：`docs/architecture/PHASE2-ROADMAP.md` §2/P1-4、§5.2 与 §7/D-02；`docs/architecture/BASELINE.md` §5、§8；`docs/ci/TEST-INVENTORY.md` 的 Feature/platform gates；`docs/CONFIG.md` 与 `docs/TESTING.md` 当前文本；`kernel/Cargo.toml`。本草案基于 `origin/main` `312bc69dfe1a29a74a2e4f82959e2d91a00e8fcc`（2026-12-31T03:48:57+08:00，`Compare reviewed local attempts against one committed parent (#566)`）；编写期间主线由 `5f03b3a` 快进到该提交后已重跑全部实测。动工前与提交前均用 `gh pr list --state open --json files` 核对，无开放 PR 修改本文件路径。

## 1. 实测环境与复算口径

| 项 | 值 |
|---|---|
| 平台 | Windows 11 ARM64（`win32 10.0.26300 arm64`），PowerShell 7.6.6 |
| Rust 工具链 | `rustc 1.99.0 (b940084d7 2026-09-28) (Rev2, Built by MSYS2 project)`；`cargo 1.99.0 (5f94df478 2026-08-27) (Rev2, Built by MSYS2 project)` |
| Cargo 设置 | 共享 `CARGO_TARGET_DIR`（跨多次运行已有缓存，**不是干净构建计时**）；`CARGO_BUILD_JOBS=4`、`CARGO_INCREMENTAL=0`、`CARGO_TERM_COLOR=never`；全部加 `--offline --locked --manifest-path kernel/Cargo.toml` |
| 计时 | PowerShell `Stopwatch` 包住完整 `cargo` 命令的墙钟，四舍五入到 0.1 s；仅作相对参照 |
| 失败枚举 | 两个失败组合使用 Cargo 1.99.0 的 `--keep-going`，否则 Cargo 在首个失败目标后可能提前停止，单目标探测会漏计 |

复算命令（仓库根目录）：

```powershell
cargo check --offline --locked --manifest-path kernel/Cargo.toml --all-targets
cargo check --offline --locked --manifest-path kernel/Cargo.toml --all-features --all-targets
cargo check --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --lib
cargo check --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --features sqlite --all-targets
cargo check --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --features browser-host --all-targets
cargo check --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --all-targets --keep-going
cargo check --offline --locked --manifest-path kernel/Cargo.toml --no-default-features --features ureq --all-targets --keep-going
```

## 2. feature 定义（`kernel/Cargo.toml` @ `312bc69`）

| feature | 展开后的依赖 | 说明 |
|---|---|---|
| `default` | `browser-host`、`ureq` → `base64`、`jpeg-encoder`、`png`、`rusqlite`、`ureq`、`zune-jpeg` | 与 `--all-features` 的启用依赖集相同（feature 名集合不同） |
| `browser-host` | `sqlite` + `zune-jpeg`、`base64`、`jpeg-encoder`、`png` | 隐含 `sqlite` |
| `sqlite` | `rusqlite` | 归档/SQL 相关 |
| `ureq` | `ureq` | HTTP 传输 |

带 `required-features` 的示例目标：`sqlite` → `history_probe`、`compare_context_policies`、`live_probe`、`review_attempts`；`ureq` → `resident`；`browser-host` → `browser`、`av_decision`。`review_attempts` 来自已合入的 #566（`312bc69`）。缺少对应 feature 时 Cargo 跳过这些 example，不计入失败。本 PR 不修改 `kernel/Cargo.toml`。

## 3. 本机实测结果

| 组合 | 命令要点 | 退出码 | 墙钟 | 结果与说明 |
|---|---|---:|---:|---|
| 默认（无额外 feature） | `--all-targets` | 0 | 1.9 s | 通过（74 条 warning） |
| 全部 feature | `--all-features --all-targets` | 0 | 1.1 s | 通过（74 条 warning；启用依赖集与 default 相同） |
| 无默认，仅库 | `--no-default-features --lib` | 0 | 0.7 s | 通过（26 条 warning） |
| 仅 sqlite | `--no-default-features --features sqlite --all-targets` | 0 | 1.6 s | 通过（78 条 warning）；**不同于**固定基线记录 |
| 仅 browser-host | `--no-default-features --features browser-host --all-targets` | 0 | 1.6 s | 通过（隐含 sqlite；74 条 warning） |
| 无默认，全目标 | `--no-default-features --all-targets --keep-going` | 101 | 13.0 s | **失败**：10 个集成测试目标（见 §4）；101 条 warning |
| 仅 ureq，全目标 | `--no-default-features --features ureq --all-targets --keep-going` | 101 | 11.8 s | **失败**：与上行相同的 10 个集成测试目标（见 §4）；101 条 warning |

说明：

- 上表 warning 数是 Cargo 输出中以 `warning:` 开头的行数，不是 clippy 计数，也未与任何 warning 棘轮比较；本文件不把它们作为质量门禁数据。
- **仅 sqlite 的历史差异**：`docs/architecture/BASELINE.md` §5 在固定提交 `42158a9acd06fde15db050d1594824922a991d4d` 记录该组合因测试目标 `w5_input` 的 6 处 unresolved import `base64` 失败。当前树通过；`git show e1697f7 -- kernel/Cargo.toml` 显示 #488（`Stage formal audio only for the selected live Trigger and reject wildcard dispatch`）加入了无条件 dev-dependency `base64 = "0.22.1"`（注释：input/CLI tests independently decode the WAVE data URL without a browser），不再依赖 `browser-host` 才启用的 optional dependency。本文件只记录差异，不改写 `BASELINE.md` 的历史快照。
- 两个失败组合的 `--keep-going` 输出中，未出现 lib 或 bin 目标（`hr-host`）失败条目；`--no-default-features --lib` 单独通过。失败集中在集成测试目标。

## 4. 失败目标明细（两个失败组合相同）

`--keep-going` 列出相同的 10 个集成测试目标；下表“首个错误”来自对每个目标单独执行 `cargo check --offline --locked --no-default-features [--features ureq] --test <name>` 的复现（两模式首个错误一致，退出码均为 101）：

| 集成测试目标（`kernel/tests/<name>.rs`） | 首个错误 | 当前开放 PR 占用 |
|---|---|---|
| `goals_cli` | `E0433` cannot find module or crate `rusqlite` | 无 |
| `goal_contract` | `E0433` cannot find module or crate `rusqlite` | 无 |
| `recovery_hrhost` | `E0432` unresolved import `hyperreactor_kernel::history` | 无 |
| `recovery_macro_workflow` | `E0432` unresolved import `hyperreactor_kernel::history` | #534（`maint/test-warnings-20261231`） |
| `fix_concurrent_model_rounds_r2` | `E0432` unresolved import `hyperreactor_kernel::archive_host` | 无 |
| `trigger_wiring` | `E0599` no method named `archive` on `&mut Host` | 无 |
| `provenance_query` | `E0432` unresolved imports `archive_host`, `history` | 无 |
| `recovery_process` | `E0599` no method named `archive_mut` on `Host` | 无 |
| `recovery_operator_contract` | `E0432` unresolved import `hyperreactor_kernel::history` | #248（`dsh/linux-portability`） |
| `recovery_scripted` | `E0599` no method named `archive` on `Host` | #534（`maint/test-warnings-20261231`） |

说明：

- 这些失败来自未启用 `sqlite` 时集成测试仍引用 sqlite/archive 门控的 crate、模块或 `Host` 方法；这是编译期证据，不评价这些目标在启用 `sqlite` 时的运行结果。
- 占用列是本次实测时 `gh pr list --state open --json files` 的快照；未列出的目标文件也可能随后被新 PR 占用，修复前必须重新核对。本 PR 不修改上表任何测试文件。
- 其余 7 个失败目标当前未被开放 PR 占用，但修复方式（为测试补 feature 门控或把整文件限定到 `sqlite`）属于 D-02 及后续独立 PR，本文件不实施部分修补；#534 与 #248 占用的 3 个目标需等其合入或协调。另外 #417/#267 占用 `w5_input.rs` 与 `docs/CONFIG.md` 等（`w5_input` 当前在仅 sqlite 下已通过）。

## 5. 反向 feature 测试实跑结果（此前无 CI 入口）

`docs/ci/TEST-INVENTORY.md`（固定基线 `0a0057311aa61c9f1e85b07cab210d910038b96a`）指出 4 个 `#[cfg(not(feature = …))]` 测试在 `--all-features` 下不激活、当前脚本也无入口；`.github/workflows/ci.yml` 的 Rust 步骤为 `cargo run --locked --example tg_demo`、`cargo check --locked --all-features --all-targets` 和 4 个 contract/ring 目标测试，随后是 `npm test`，同样不会编译运行它们。在 `312bc69` 本机逐项执行：

| 目标与用例 | cfg 条件与命令 | 结果 |
|---|---|---|
| `active_vision`：`an_accepted_view_without_a_jpeg_encoder_aborts_instead_of_sending_a_substitute`（`kernel/tests/active_vision.rs:570`） | `#[cfg(not(feature = "browser-host"))]`；`--no-default-features --features sqlite --test active_vision -- <name> --exact` | exit 0；1 passed、0 failed、9 filtered；墙钟 2.5 s（测试 2.19 s） |
| `candidate_source`：`embedded_vision_requests_raw_and_publishes_exact_bgra_pixels`（`kernel/tests/candidate_source.rs:563`） | `#[cfg(not(feature = "browser-host"))]`；`--no-default-features --features sqlite --test candidate_source -- <name> --exact` | exit 0；1 passed、0 failed、53 filtered；墙钟 0.6 s（测试 0.24 s） |
| `boost_ttl`：`durable_budget_recovery_is_refused_without_archive_support`（`kernel/tests/boost_ttl.rs:1323`） | `#[cfg(not(feature = "sqlite"))]`；`--no-default-features --test boost_ttl -- <name> --exact` | exit 0；1 passed、0 failed、18 filtered；墙钟 0.3 s（测试 0.02 s） |
| `host_process`：`standalone_operator_commands_refuse_storage_without_echoing_arguments`（`kernel/tests/host_process.rs:736`） | `#[cfg(not(feature = "sqlite"))]`；`--no-default-features --test host_process -- <name> --exact` | exit 0；1 passed、0 failed、42 filtered；墙钟 0.7 s（测试 0.18 s） |

说明：

- 这里只运行了上表 4 个精确用例；未运行这 4 个目标的全部用例，也未运行最小 feature 下的完整测试套件。`host_process` 还包含 ignored 用例和运行期前置条件。
- 4 个用例通过只证明这些精确 feature 组合下的本地合成执行结果，不把最小 feature 组合提升为受支持配置。是否把反向测试接入 CI（例如单独的 sqlite-only/no-default smoke）属于 D-02/CI 决策；本 PR 不修改 `package.json` 或工作流（`package.json` 仍被 #248 占用，工作流改动超出当前 token 权限）。
- 4 个测试所在文件中 `host_process.rs` 当前被 #248 占用；本 PR 仅读取与执行，不修改。

## 6. 文档矛盾与 CI 覆盖现状

- `docs/CONFIG.md:3` 写：“默认构建启用浏览器、SQLite 和网络传输。嵌入式使用可通过 `cargo build --locked --manifest-path kernel/Cargo.toml --no-default-features` 构建精简内核和宿主……需要归档但不需要浏览器时可追加 `--features sqlite`。”
- `docs/TESTING.md:103` 写：“The default features include the browser host, SQLite archive and HTTP transport. A feature-minimal host is outside the supported alpha configuration.”
- 两段文本在 `312bc69` 同时存在。`docs/CONFIG.md` 被 #267/#417 占用，`docs/TESTING.md` 被 #248 占用，本 PR 不修改它们；需要 D-02 选定单一支持声明并决定是否修正文档与测试/CI 假设。`docs/architecture/BASELINE.md` §5 也记录了同一矛盾，并提醒不得宣称“所有 feature 组合受支持”。
- `.github/workflows/ci.yml` 当前只有 `windows-latest` 的 `core` 作业，Rust 编译检查仅 `--all-features --all-targets`；没有 feature 组合矩阵作业，也没有上述 4 个反向测试的入口。本快照未重新查询 GitHub ruleset/required checks，也不把任何草稿工作流当作已启用门禁。

## 7. D-02 待决问题（本文件不替决策）

1. 受支持的 alpha 配置包含哪些 feature 组合？除默认/`--all-features` 外，是否支持 `--no-default-features --lib`、`--no-default-features --all-targets`、仅 `sqlite`、仅 `browser-host`（隐含 sqlite）、仅 `ureq`，以及本次未测的 `sqlite`+`ureq`？
2. `docs/CONFIG.md` 与 `docs/TESTING.md` 的矛盾如何统一：保留并兑现精简构建承诺，还是收窄 `CONFIG.md` 表述并把 feature-minimal 明确排除在 alpha 之外？
3. §4 的 10 个失败集成测试目标如何处置：按 `sqlite`/`browser-host` 假设补门控或独立测试文件，还是声明它们只在默认/`sqlite` 组合受支持？其中 3 个文件被 #534/#248 占用，需排序或协调。
4. §5 的 4 个反向 feature 测试是否纳入 CI 的 feature 定向 smoke，还是仅保留为手动证据并明确不受支持？
5. 是否增加 feature 组合 CI 作业、在哪类平台运行（Windows 与待 Astra 的 Debian x86-64 #481）、阻塞级别如何？工作流改动需维护者协调与相应权限。
6. P1-1 相关：`perf` 是否独立 feature、CLI `RecordingDevice` 如何在最小 feature 下保留（#248 合入后再评估，本文件不决定）。
7. `kernel/Cargo.toml` 后续变更（#566 已新增 `review_attempts` 示例）后，本矩阵如何复跑与更新？

## 8. 未验证事项与限制

- `cargo check` 只覆盖编译面，不覆盖链接、发布构建、运行行为或完整测试；除 §5 的 4 个精确用例外，未运行任何最小 feature 组合的测试套件。
- 未测试 Windows x64、Linux/Debian x86-64（待 Astra，#481）、macOS 或其他架构，未测试 release，未测试 `sqlite`+`ureq` 组合，未测试 doctests、clippy、fmt、rustdoc。
- 耗时来自共享 target dir 缓存，不是 clean build，不用于性能结论；warning 行数未与棘轮比较。
- 失败目标列表来自 Cargo 1.99.0 `--keep-going` 的 `could not compile` 输出与逐目标首错复现；不排除受平台条件或后续 Cargo 行为影响的目标差异。占用列为实测时快照。
- Windows-only 模块（`managed`/`isolation`）可能改变其他平台结果；本文件不把 Windows 结果外推到 Linux。

## 9. 变更边界与回滚

- 仅新增本文件 `docs/architecture/FEATURE-MATRIX.md`；不修改 Cargo features/默认值、`kernel/Cargo.toml`、`package.json`、`.github/workflows/`、`docs/CONFIG.md`、`docs/TESTING.md`、`docs/TRANSPORT.md`、`docs/architecture/BASELINE.md`、`docs/architecture/PHASE2-ROADMAP.md` 或任何源码/测试。未改变产品行为、门禁或支持声明，未解决 D-02。
- 回滚：删除本文件（或 revert 单提交）即可，纯文档无状态迁移。
