# Harness 侧 RSI 的离线多轮合成 MVP（2026-12-30）

状态：已实现、可离线复验。它是[路线图](../../ROADMAP.md)第 31 行与
[2026-12-29 方向](2026-12-29-trigger-directions.md)第 59 行所说的 Harness 侧 RSI 的
**起点示例**：单轮固定的 [evaluate_program_routes](../../kernel/examples/evaluate_program_routes.rs)
之外，加入校准驱动生成器、一次性 gate 留出分片、总预算账本、回滚确认与最终独立审计。

**诚实定性：这只是固定合成夹具上的 protocol MVP，不是真实 RSI，也不是持续自我改进的证据。**
它只评分预装的不同 program id/version 的简单检测规则；不评分模型质量，不调用模型、provider、
网络或麦克风，不估算 token、美元或耗时。所有数字都只对这份合成夹具成立。

实现文件：[kernel/examples/evaluate_rsi_rounds.rs](../../kernel/examples/evaluate_rsi_rounds.rs)
（自动发现的 example，不改 kernel/Cargo.toml、kernel/src、旧 example、package.json/test:infra）。
可复制的数据集与程序都在示例内部：参数化规则、固定 program pin、无随机数、无墙钟依赖
（Host 时钟为 ProbeClock）。

## 1. 命令与输出

~~~sh
# 默认运行：4 行 round JSON + 1 行 summary JSON，exit 0
cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example evaluate_rsi_rounds

# 只在命令行入口设一次总预算；不是按轮额度
cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example evaluate_rsi_rounds -- --budget 50

# 20 个内嵌测试
cargo test --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example evaluate_rsi_rounds

# 从文件复算一份报告（默认夹具与规范检测器；见第 10 节边界）
cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example evaluate_rsi_rounds -- --verify-report report.jsonl
~~~

stdout 是**评分者的报告**，不是生成器的输入。生成器只拿到第 4 节的 CalibrationLedger。
默认输出保留每轮 case 的 expected/alert 明细（供复算），没有把 gate/audit 数据传给生成器的路径。
stderr 只应出现 cargo 自身信息；默认运行与 --budget 运行均 exit 0。

## 2. 固定夹具与程序库

规则：`alert = value - weight * noise >= threshold`（整数比较），记为 (weight, threshold)。
每个规则是独立预装程序：program id = `100 + 10*weight + (threshold-1)`，
version = `200 + 同一索引`；weight 0..=3、threshold 1..=10，共 40 个 pin。
基线是 (0, 8)：program 107 / version 207（等价于 value >= 8）。

三个互斥 split（全部 id 与 (value, noise) 特征元组互不重复，另含不计分确认探针 (6,2)）：

| split | ids | 说明 |
| --- | --- | --- |
| Calibration | 1–4 | 生成器与校准门可见：(2,1)F, (5,1)T, (3,2)F, (9,2)T |
| GateHoldout 5 片 | 10–53 | 每片 4 条；只有过了校准门才分配下一片。默认只用片 0（ids 10–13）与片 1（ids 20–23） |
| FinalAudit | 100–107 | 8 条；终止前不参与生成、门控或决策；只在停后各测一次 |
| 确认探针 | — | (6,2)，不计分；期望回复由被 pin 的 spec 公式推出 |

默认导出：HoldoutQuota capacity=5；切成 4 条一片。校验器 `check_dataset_disjoint`（测试）确认
所有 id 唯一、所有 (value, noise) 唯一（含探针）。

## 3. 程序与确认证据（不是只看返回值）

每个测量经同样的 Host 路径：Ring1 driver program 10 读入 (value, noise)，call Ring2 worker；
worker 用实际被路由到的预装程序计算 alert 并回 `[program, version, alert]`。评分者：

- 在 `host.deliver` 前核对当前配置的 target 确实 pin 到期望的 (program, version, function)；
- 要求 bus 上 driver 与 worker 各恰有 1 个 ProgramStarted 与 1 个 ProgramFinished；
  核对 program id、function、同一 round、finished 状态，并拒绝 detached 的 finish；
- 再次读回配置确认 pin 未被改走；核对 driver 实际收到的回复三元组等于被 pin 的 program/version；
- 超时、未 settle、多/少事件、错误回复一律不是有效分数：外壳（program, version）正确但 alert 不等于该 pin 规则输出时，classify 返回 CallFailure::Misreply（不 panic）；该臂失败、score=null，已准入调用照扣，并走 failed_candidate → 回滚旧 pin → 独立确认。

确认 (`confirm`) 是不计分的 (6,2) 调用，期望 alert 直接由该 spec 的公式推出，不是按路线写死。
采纳候选前要确认 candidate；回滚后要另发一次独立调用确认旧 pin；两者都走完整事件与回复核对。
`ConfirmRecord` 记录 ok、program、version、function、实际 alert（若有）、expected_alert、
当时的 config_version、error。

## 4. 仅校准驱动的生成器

`propose(round, &CalibrationLedger, &SearchState) -> Option<Proposal>` 是纯函数。输入只有：

- 校准 cases（含标签；校准集本来就是允许看的）；
- 初始基线的校准计数 reference；
- 之前每次提案的校准结果 attempts：spec 与 Option<Score{correct,false_alarms}>（失败为 None）。

它**没有** gate/audit 的标签、特征、分数或 id 列表，也没有上轮 gate 结果、当前 champion、
预算信息。`round` 只写进报告的 proposal.round，不参与任何分支（测试用同一 ledger 传
round=1 与 round=7 得到相同 spec 与 basis）。

规则（锚点 = 最后一条有分数的校准尝试，否则初始基线 + reference）：

| 情形 | generator_basis.reason | 行为 |
| --- | --- | --- |
| 锚点校准全对且无假报 | calibration_saturated | weight+1，取覆盖全部校准正例的最低正例边界，并要求负例全部低于它 |
| 漏报 > 假报 | misses_dominate | 同 weight 降阈值到最低正例边界；边界已试则依次向上尝试未试的更低阈值 |
| 假报 > 漏报 | false_alarms_dominate | 抬高到“最高负例边界 + 1”以上 |
| 相等但未饱和 | balanced_errors | 先抬高 1，再降低（备用规则，默认路径不触发） |

固定 tie-break：按 weight 升序、阈值取能覆盖校准正例的最低值；取第一个未试的合法 spec。
只有对锚点校准严格提高的候选才会被提出（锚点已饱和时要求新 weight 也校准全对），
所以提案序列本身也是校准驱动的。每次 basis 记录 anchor、anchor_source、校准计数
(correct/false_alarms/misses)、reason/rule、候选 weight/threshold、tried_before 与 tie_break。

**这是同进程的类型/结构纪律 + 反事实测试，不是安全隔离。** `CalibrationLedger` 里没有 gate/audit
字段；测试把 gate 标签或 audit 标签整体取反后重跑，验证提案序列逐项相同（见第 9 节）。
恶意生成真实代码的候选、跨进程隔离与资源沙箱不在本例范围。

## 5. 一轮的精确流程（v 为 ConfigVersion）

每轮先做 preflight：未到 max_rounds；Host 已 settle；总账本剩余（扣除 audit 预留）≥ 本轮最坏
18 次；两端剩余 fire 足够；当前 revision 仍等于记录值且其后续 4 个 ConfigVersion 都存在
（否则 NoRollbackRevision，不写任何配置）；然后生成提案并冻结为 `proposal`。

1. 当前 champion 在 Calibration 上测 4 次（CalibrationChampion）。
2. `replace_config` 把 target pin 改成候选（SelectCandidate，v+1）——此时候选尚未被评分。
3. 候选在 Calibration 上测 4 次（CalibrationCandidate）。
   - 调用失败/超时：候选 calibration 为 null，不记半截分。
   - 若候选 correct 不严格大于 champion 的 correct → `reject_calibration`，不占 gate 配额。
4. 只有过了校准门，才把**下一片未用** GateHoldout 记为 consumed=true（在读标签或发任何 gate
   测量之前），然后才读该片。无可用片（capacity 用完）→ `holdout_exhausted`，不发 gate 调用。
5. 同片先测 champion、再测候选（各 4 次）。因为此刻路由还是候选，需要：
   - 用评分者开轮时保存的旧配置快照前向恢复 champion（RestoreChampion，v+2），测 GateChampion；
   - 再选回候选（ReselectCandidate，v+3），测 GateCandidate。
   这一步多花配置版本但不多花测量调用；它同时保证“gate 只在校准门后读取”与“两臂同片实测”。
6. 门控规则（`improves` 的沿用）：校准严格提升 且 candidate_gate.correct ≥ champion_gate.correct
   且 candidate_gate.false_alarms ≤ champion_gate.false_alarms。不满足 → `reject_held_out`。
7. 只有过门控的候选才得到独立不计分的 ConfirmCandidate（1 次）。ok 才 `accept`（保留候选）。
   失败/错回复 → `reject_unconfirmed`，不是 accept。

**一切非 accept 都回滚**（除了 Unsettled 与已经失败的 rollback edit）：把评分者开轮时保存的旧
配置内容（含原 pin）用**更高** ConfigVersion 写回（Rollback，通常 v+4），不倒退版本；随后
必须发一次独立 ConfirmChampion（1 次）。确认成功才 `restore_confirmed=true`；否则
`restore_confirmed=false`、decision/stop_reason 都是 `restore_unconfirmed`，不得宣称已恢复。
`restore_unconfirmed` 是停止状态：不再生成提案、不再发调用（预算允许也只用于最终审计，且它
不跑）。

Decision 取值：accept、reject_calibration、reject_held_out、reject_unconfirmed、
failed_candidate、holdout_exhausted、restore_unconfirmed、rollback_failed、unsettled。

- 候选在 calibration/gate 任一次有效调用失败（如 call grant 被撤，或外壳正确但 alert 错误的 misreply）→ calibration 或 gate 候选
  score 为 null（已测的另一半不影响）；slice 已 consumed；回滚 + 确认；决定 failed_candidate，
  失败证据保留在 error、charges 与 bus 事件。
- 回滚 edit 失败（版本冲突等）→ `rollback_failed`，不覆盖 external newer，restore_confirmed
  为 null，不谎称确认。
- 超时/未 settle → `unsettled`：立即停止，**不再改配置、不再确认**，restore_confirmed 为 null；
  任何 Unsettled 都把 `active.confirmed=false`——包括本轮尚未切换路由、一开始就 champion calibration 超时的情形。

版本账本（默认运行）：r1 1 → pick 2 → restore 3 → re-pick 4 → rollback 5；
r2 5 → 6 → 7 → 8（accept 停在 8）；r3 8 → 9 → rollback 10；r4 10 → 11 → rollback 12；
审计 12 → 13（测初始基线）→ 14（测最终 champion）。每轮的 edits 数组逐条记录
{kind, spec, config_version}，校验器逐条重算；绝不把 ConfigVersion 回退。

## 6. 总预算账本、配额与审计预留

只有一个 `Ledger`：`limit`、`spent`、`charges: Vec<Charge>`。`limit` 只在入口设一次
（`--budget N` 或默认 88）。`Charge` 一条 = 一个 unit = **一次被准入的测量调用**，记
{round, stage, spec, units: 1}；stage 为 calibration_champion / calibration_candidate /
gate_champion / gate_candidate / confirm_candidate / confirm_champion / audit_baseline /
audit_champion。不估算 token、美元、耗时或 CPU。

- 每次 classify 在 `host.deliver` **之前**检查并预留 1 unit；余额不足直接返回 CallFailure::Budget，
  绝不调用 deliver（`budget_is_one_pool...` 的零余额测试断言 bus seq 不再变）。
- deliver 返回 0（未准入）→ 退款，spent 与 charges 都不留；该次也没有 ProgramStarted。
- 一旦 admitted（deliver==1）：即使程序失败、超时、错回复，也已计费（失败调用照扣）。
- `spent == Σ charge.units == driver ProgramStarted 数`。默认规范运行里每个测量两端各
  1 个 ProgramStarted，所以 worker 的 ProgramStarted 也等于 spent（测试断言 68 == 68 == 68）。
  故障注入（撤 grant 等）时 driver 仍等于 spent，worker 可能少；不得用 worker 数反推预算。
- 每轮开始前要求 `limit - spent - reserved_for_audit ≥ 18`。最坏一轮 =
  2×4 校准 + 2×4 gate + 2 次确认（candidate 与 rollback）= 18。audit 预留 =
  2×8 = 16（初始基线与最终 champion 各测一次）。轮次永远不能动这 16。
- 默认 `budget=88 = 4×18 + 16`；默认实际花费 68 = 52（17+17+9+9）+ 16 审计。

限额扫描（默认夹具；均由真实测试跑出并复算）：

| --budget | rounds_run | stop_reason | 最终 spent | final_audit |
| --- | --- | --- | --- | --- |
| 0–15 | 0 | budget_exhausted_before_round | 0 | skipped: budget_unavailable |
| 16–33 | 0 | budget_exhausted_before_round | 16 | ran，baseline vs baseline，improved=false |
| 34–50 | 1 | budget_exhausted_before_round | 33 | ran，improved=false |
| 51–67 | 2 | budget_exhausted_before_round | 50 | ran，improved=true |
| 68–76 | 3 | budget_exhausted_before_round | 59 | ran，improved=true |
| 77 及以上 | 4 | round_limit | 68 | ran，improved=true |

例：`--budget 17` → rounds_run=0、stop_reason=budget_exhausted_before_round、spent=16（仅审计，
保留额度被用掉；轮次一次也不开始）、active=baseline v1 confirmed。轮次停止后只可能再花
预留内的最终审计；终态之后零新调用。上限不足 16 时不跑审计并如实 skip。

配额：`holdout_quota` 记录 capacity、consumed_slices[{round,slice,case_ids}]、unused。
只有过了校准门的轮次才消耗下一片；读取前即 consumed；失败/拒绝也烧掉，不复用；校准拒
不消耗。默认消耗 2 片（r1 片 0、r2 片 1），unused=3。把 capacity 设为 1 的测试：r1 烧片 0
被 gate 拒，r2 校准过线但无片 → decision=holdout_exhausted、stop_reason=holdout_exhausted，
该轮没有任何 gate 调用，片 0 不被复用。

火限：`limits.max_fires` 与预算独立。每轮开始前要求两端 `remaining_fires > 18`；不满足即
`fire_limit_before_round` 停轮（未开始则零测量）。默认无火限。测试 fires=19：r1 用 17 次、
剩 2 次不能开 r2 → fire_limit_before_round，spent=17，审计因 `can_spare_fires(16)` 不满足而
skip_reason=fire_limit。fires=18：r1 不开，但 18>16，审计仍可跑 baseline-vs-baseline 16 次。

终止原因：round_limit、budget_exhausted_before_round、holdout_exhausted、restore_unconfirmed、
rollback_failed、no_rollback_revision、fire_limit_before_round、generator_exhausted、unsettled。
其中只有干净的已确认停止且预算/火限够时才做 FinalAudit；否则 final_audit.ran=false 并给
skip_reason 或 error。

`skip_reason` 也由停止状态重算：非干净停止或停止时尚未确认 → unconfirmed_state；已确认干净
但总预算不够 16 → budget_unavailable；否则火限（`summary.fire_limits` 与轮次 charges 重算）
不足 → fire_limit；否则审计应当运行（ran=true）或携带 error。Unsettled 一律归入 unconfirmed_state；
规范运行不会出现 unsettled_state。

最终审计（只在终止后）：对 FinalAudit 8 条，先测初始基线 baseline（若当前 champion 不是基线，
前向编辑一次到基线），再测最终 champion（若不同，再前向一次回来）。每臂只测一次；两臂都套用
完整事件/回复证据。默认 champion=C2≠基线，所以审计版本为 start=12、baseline=13、final=14。
`improved = final.correct > base.correct 且 final.false_alarms <= base.false_alarms`。
默认：初始基线 4/8（correct=4, false_alarms=2），最终 champion 7/8（correct=7, false_alarms=1），
improved=true。审计不会改回任何决定；默认审计后 active=program113/v213、config_version=14、
confirmed=true。

## 7. 报告字段与纯函数复算

逐轮记录（`record="round"`）：schema、round、`proposal{round, spec, generator_basis}`、
`calibration{champion, candidate, improved}`（每项是带 cases[{id,expected,alert}] 的
ScoreDetail{correct,false_alarms,cases}；未测/失败为 null）、
`gate{slice_index,case_ids,consumed,champion,candidate,passed}` 或 null、
decision、`confirm{candidate,rollback}`、`config{before{spec,config_version},
candidate_version,rollback_version,after{spec,config_version},edits[]}`、restore_confirmed、
error、`budget{limit,spent_before,spent_after,charges[]}`、next_generator_inputs（仅为候选的
校准 Score 或 null）。

summary（`record="summary"`，最后一行）：schema、claims="synthetic_fixture_only"、
max_rounds、rounds_run、stop_reason、accepted、rejected、active{spec,config_version,confirmed}、
holdout_quota{capacity,consumed_slices,unused}、budget{limit,spent,reserved_for_audit,charges[]}、
fire_limits{worker_max_fires,driver_max_fires}（结束时配置的每 Trigger 火限，null=无限；与轮次 charges
一起用于重算 FireLimitBeforeRound 和审计 skip fire_limit）、
final_audit{ran,skip_reason,audit_ids,champion,versions{start_version,baseline_version,
final_version},initial_baseline,final_champion,improved,error}。

`verify_report(&rounds, &summary)` 是规范 CLI 使用的纯函数（不碰 Host、不重跑）：固定
`max_rounds=DEFAULT_MAX_ROUNDS=4`（没有 --max-rounds 入口）、`gate_capacity=5`。测试中的非规范
选项（更小 max_rounds/gate_capacity）走 `verify_report_with(rounds, summary, VerifyLimits{...})`；
CLI 不暴露该入口。由明细重算并核对：

- 每个 ScoreDetail 与对应夹具的 case 顺序/id/expected 一致，alert 必须等于该 pin 的规则输出，
  并按 alert 重新计数 correct/false_alarms；
- calibration.improved、gate.passed、各 decision 都由重算后的分数与确认证据导出；确认的
  config_version、ok/alert/error 也逐项核对；ok 确认 error 必须为 null，失败确认 error 必须是
  精确的 wrong-reply 文本或已知 call failure；
- 生成器：用报告里的候选校准分数按轮重建 CalibrationLedger，调用 `propose` 重算整份
  proposal（含 generator_basis 的 anchor/anchor_source/reason/rule/计数/tried_before/tie_break）
  并逐字段比较；已失败候选只留下 score=None 的历史；round.error 绑定失败阶段与
  CallFailure（unverified/misreply/budget 等）或精确 deterministic 文本；空 error 的轮只能是
  无失败的 accept/reject_calibration/reject_held_out；
- 配置版本：before 续接上轮 after；每条记录的 edit 版本逐次 +1、来源 spec 合法、after 等于
  最后一条 edit；accept 必须停在 ReselectCandidate；reject 必须有回滚 edit 且 restore_confirmed
  与确认 ok 一致；rollback_failed/unsettled 不得声称回滚或确认；rollback_failed 后 after 可以
  是更高的 external 状态；
- 仅在有 gate 时消耗下一片、slice 序号 = 已耗片数、case_ids 等于夹具该片、consumed=true；
  holdout_quota.capacity == VerifyLimits.gate_capacity（规范为 5），consumed/unused 重算；
- 预算：每轮 spent_before 续接、charges 之和 = spent_after、每轮开始前
  limit - spent_before - reserved ≥ 18、limit 全程一致、summary 总 charges = 全部轮次 charges
  接审计尾部、spent = Σunits = 轮次 spend + 审计数、≤ limit；
- stop_reason 逐种由明细证明，不再有 `_ => {}` 放行：round_limit 需 rounds_run==max_rounds 且
  末轮是可直接继续的决定；budget_exhausted_before_round 需 rounds_run<max_rounds、下一轮
  spendable room<18 且末轮可继续；holdout_exhausted 需末轮该决定且 consumed==capacity；
  restore_unconfirmed/rollback_failed/unsettled 需末轮同名决定（0 轮 Unsettled/RollbackFailed
  没有证据，拒绝）；no_rollback_revision 需 max_rounds 未到、预算/火限仍够且末轮 after
  版本 +4 溢出；fire_limit_before_round 需预算 room≥18 但仍不够下一轮火限（由 fire_limits
  与轮次 charges 重算）；generator_exhausted 还需预算/火限/版本均可开轮而按历史重算
  `propose(next_round)==None`。任一 stop_reason 或其单字段篡改不能由明细证明即失败；
- 停止时的 confirmed 由末轮决定与 rollback 确认重算：accept/成功回滚确认→true，
  restore_unconfirmed/rollback_failed/unsettled→false（D4：Unsettled 总是 false）；skipped
  final_audit 的 skip_reason 必须等于按上述停机态/预算/火限重算的期望值，active.confirmed 必须
  等于停止时 confirmed，active.spec/version 与 champion 必须匹配；ran 时则必须在应运行状态、
  审计版本/分数/charges 正确且 active.confirmed=true；
- final_audit：审计只在干净已确认停止后发生；audit_ids 是未触碰的 100–107；审计版本正好是
  start / start+1 / start+2（champion==baseline 时不编辑）；两个 ScoreDetail 重新核对并按
  公式重算 improved；审计 charges 恰为 2×8 且 stage/spec 正确；active 与审计后状态一致。

`--verify-report FILE` 读入 JSONL（容忍 UTF-8 BOM）再调用 `verify_report`；成功打印
`{"verified":true,...}` 并 exit 0，失败非零。测试对默认报告逐项改动任一分数、单条 case 的
alert、任一 charge 的 units/stage、删一条 charge、spent、accepted、decision、slice 用量、
audit improved、audit 明细、版本、claims、next_generator_inputs，以及 generator_basis 的
reason/rule/anchor/anchor_source/计数/tie_break、round.error、confirm.error/config_version、
summary.stop_reason（含 fire_limit_before_round / generator_exhausted / no_rollback_revision /
unsettled 等原放行分支）、max_rounds、active.confirmed、final_audit.skip_reason 等，全部必须
校验失败。--budget 0/17 与所有 canonical sweep 报告必须 verified:true。

注意：该复算器面向**默认夹具 + 规范检测器 + 规范 max_rounds=4/capacity=5** 的报告。带自定义
检测器（故障注入/标签翻转）或非规范 max_rounds/capacity 的实验报告不保证通过 `--verify-report`
（测试里用 `verify_report_with` 显式传入对应 limits）；那些路径由第 9 节测试单独核对其行为。

## 8. 默认运行的精确预期（2026-12-30 实跑）

stdout 5 行 JSON（4 round + 1 summary），exit 0。逐轮关键值：

| round | spec (w,t / program:version) | generator_basis.reason | cal champion→candidate | gate (slice) champion→candidate | decision | edits 版本 | spent_after |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | (0,5) / 104:204 | misses_dominate (3,0,1) | 3,0 → 4,0 (improved) | 片0: 4,0 → 2,2, passed=false | reject_held_out | 2 sel, 3 restore, 4 re-pick, 5 rollback | 17 |
| 2 | (1,4) / 113:213 | calibration_saturated (4,0,0) | 3,0 → 4,0 (improved) | 片1: 3,0 → 4,0, passed=true | accept | 6 sel, 7 restore, 8 re-pick (after=8) | 34 |
| 3 | (2,3) / 122:222 | calibration_saturated (4,0,0) | 4,0 → 4,0 (not improved) | null（不消耗） | reject_calibration | 9 sel, 10 rollback | 43 |
| 4 | (3,2) / 131:231 | calibration_saturated (4,0,0) | 4,0 → 4,0 (not improved) | null（不消耗） | reject_calibration | 11 sel, 12 rollback | 52 |

各拒绝轮 restore_confirmed=true 且 rollback confirm ok（program/version 为当轮旧 pin：r1 是
107:207；r3/r4 是已接受的 113:213）。r1 confirm.rollback.alert=false（基线在 (6,2) 的期望），
r2 confirm.candidate.alert=true（(6,2) 对 C2：(6-2)>=4），r3/r4 confirm.rollback.alert=true。
每轮 error 为 null（规范运行）。

summary 关键值：max_rounds=4、rounds_run=4、stop_reason="round_limit"、accepted=1、rejected=3、
claims="synthetic_fixture_only"、active={spec:113:213(w1,t4), config_version:14, confirmed:true}、
holdout_quota={capacity:5, consumed_slices:[r1 片0 ids10–13, r2 片1 ids20–23], unused:3}、
budget={limit:88, spent:68, reserved_for_audit:16, charges: 68 条}、
final_audit={ran:true, audit_ids:[100..107], champion:113:213, versions:{start_version:12,
baseline_version:13, final_version:14}, initial_baseline:{correct:4,false_alarms:2},
final_champion:{correct:7,false_alarms:1}, improved:true, error:null}。

费用构成（stage 计数）：calibration_champion 16、calibration_candidate 16、gate_champion 8、
gate_candidate 8、confirm_candidate 1、confirm_champion 3、audit_baseline 8、audit_champion 8；
合计 68 = spent = driver ProgramStarted = worker ProgramStarted。

## 9. 测试证据（cargo test 该 example：20 passed）

- `calibration_only_winner_is_rejected_on_fresh_held_out_slice`：校准 3→4 的候选在片 0 只有 2 且
  2 个假报 → reject_held_out；slice 已耗；版本 +2 的 rollback 前向恢复旧配置并经独立确认；
  旧 pin 之后仍可测；最终审计 baseline-vs-baseline 且 improved=false。
- `proposal_sequence_is_invariant_to_gate_and_audit_labels`：整体翻转 gate 标签 → 提案序列逐项
  相同但决定改变（r1 变 accept）；整体翻转 audit 标签 → 提案、所有 round（分数/门控/确认/版本/
  champion/charges/budget）逐字节相同，仅 final_audit 分数与 improved 变（true→false）。
- `calibration_feedback_not_hardcoded`：同 ledger 换 round 号提案相同；翻转一条校准标签使
  baseline 校准饱和 → 下一提案从 (0,5) 变成 (1,7)，basis 从 misses_dominate 变 saturated，
  完整运行 round 1 的 spec 随之改变；假报主导时阈值被抬高到 10。
- `splits_are_disjoint_and_inputs_unique`：id/特征元组唯一（含 (6,2)），cal/gate/audit 两两不交，
  重复 case 被检查器拒绝。
- `holdout_quota_is_consumed_once_per_validated_candidate_and_exhausts`：默认只消耗片 0、1；
  calibration reject 不消耗；capacity=1 时 r1 烧片 0 后 r2 校准过线、无 gate 调用即
  holdout_exhausted，不回滚复用旧片，rollback+confirm 成功；报告可复算。
- `budget_is_one_pool_exhaustion_stops_calls_and_audit_is_reserved`：默认 88 限额、全程不重置、
  spent=68=Σunits=driver/worker starts、rounds 52 + audit 16；限额表逐项断言（见第 6 节）；
  零余额时 classify 返回 Budget 且 bus seq 不再变（不 deliver）；active 保持已确认。
- `failed_candidate_is_rolled_back_and_never_scored`：候选 gate 第 3 条 Err → gate.candidate
  null/ passed null，slice 已耗，失败的 3 次调用仍计费（该轮 spent 16），回滚旧 pin 再确认，
  bus 上 failed finish 证据保留，未接受。
- `rollback_confirmation_failure_is_unconfirmed_and_stops`：旧 pin 确认失败 → decision
  restore_unconfirmed、restore_confirmed=false、stop 同；不再轮/不再审计；spent=17、17 个
  driver start；报告可复算且 active.confirmed=false。
- `rollback_version_conflict_or_overflow_preserves_newer_state`：在回滚前注入外部更高版本编辑 →
  回调 expected 版本冲突 → rollback_failed、rollback_version=null、restore_confirmed=null、
  外部 newer spec 与版本保留（16 次已发生调用，无回滚确认）；溢出：current+4 不足时先停
  no_rollback_revision 零测量；恰余 4 个版本时 r1 落盘到 u64::MAX 后停 r2，不饱和写。
- `wrong_confirm_reply_is_rejected_and_rolled_back_not_accepted`：候选确认回复错 → 门控过了也
  不 accept：reject_unconfirmed、回滚确认旧 pin、非 accepted；下一轮可用别的候选（此测试
  max_rounds=2 固定为 0 accepted）。
- `denied_candidate_call_fails_closed_and_rollback_is_confirmed`：撤 call grant 后候选调用被拒
  （admitted 1 次计费），worker 无该候选 ProgramStarted；candidate calibration null →
  failed_candidate → 回滚旧 pin；已准入失败照扣；worker/driver 计数与 spent 对账。
- `an_unadmitted_delivery_is_refunded_and_not_counted`：estop 后 deliver 返回 0 → 预留退款，
  spent=0、无 charge、无 ProgramStarted、bus 不前进。
- `terminal_fire_limits_are_independent_and_unsettled_never_switches_route`：max_fires 独立于
  预算；fires=19 时 r1 后因火限停、审计 skip fire_limit；fires=18 时 r1 不开但审计仍跑；
  慢程序超时 → unsettled：停止、不切路由、不确认、无后续轮/审计，spent=13，之后 drive 让
  迟到线程收尾也不再改配置。
- `wrong_alert_during_calibration_is_a_failed_candidate_not_a_panic`：候选在 calibration 输入
  (5,1) 返回壳正确但 alert=false 的错误答复（规范期望 true）→ CallFailure::Misreply，无 panic；
  calibration.candidate=null、failed_candidate、回滚+确认旧 pin、该调用计费（spent_after 7，
  cal_candidate charges 2）、worker finished 证据保留、audit 后 spent=23；verify_with{1,5} ok。
- `wrong_alert_during_gate_is_a_failed_candidate_not_a_panic`：候选 calibration 4/4 正常，gate
  片0首条 (6,5) 返回壳正确但 alert=false → gate.candidate=null/passed=null、misreply、
  failed_candidate、slice 已耗且只 1 次 gate candidate 调用计费（spent_after 14），回滚确认成功，
  audit 后 spent=30；verify_with{1,5} ok；正常 candidate/confirm 路径不回归（既有测试）。
- `champion_calibration_timeout_is_unsettled_and_unconfirmed`：baseline 在 calibration (5,1)
  睡 250ms，timeout=30ms → 第 2 次调用超时；decision/stop=Unsettled、champion=null、无 edits、
  配置仍 v1 baseline 但 summary.active.confirmed=false、skip_reason=unconfirmed_state、
  spent=2、error="champion calibration: unsettled"；verify_report ok；迟到线程收尾后仍 v1/
  confirmed=false、driver starts 仍 2。
- `verifier_binds_stop_reason_skipped_audit_and_limits`：默认报告 stop_reason 单改到
  fire_limit_before_round/generator_exhausted/no_rollback_revision/unsettled 等全部失败；
  max_rounds 4→5/99、active.confirmed、skip_reason 也失败。--budget 0（0轮/spent0/审计
  skip budget_unavailable）与 --budget 17（0轮/spent16/审计 ran）verified:true；对其
  stop_reason→unsettled、active.confirmed→false、skip_reason→fire_limit/unsettled_state、
  max_rounds→99、final_audit.error→text 等单字段篡改全部失败。CLI 对 reviewer 8 个篡改用例
  全部 exit1。
- `generator_exhausted_stop_is_proven_from_the_calibration_ledger`：max_rounds=5、默认预算下
  4 轮后因 `propose(5)==None` 停 generator_exhausted；verify_with{5,5} 通过（逐条证明预算/
  火限/版本可开轮且生成器无提案）；同一报告用规范 verify_report（max_rounds=4）被拒绝。
- `report_is_recomputable_and_any_single_tamper_fails`：JSONL 往返 + verify_report 得出
  Recomputed{rounds_run:4, accepted:1, rejected:3, spent:68, consumed_slices:2,
  audit_improved:true, final_config_version:14}；30 种单点篡改全部必须失败（新增
  generator_basis reason/rule/anchor/anchor_source/counts/tie_break、round.error、
  confirm.error、confirm.config_version 等）。
- `default_run_is_multi_round_and_ends_with_independent_audit`：4 轮、stop round_limit、
  1 accept / 3 reject、提案路径 [(0,5),(1,4),(2,3),(3,2)]；audit id 从未出现在任何轮次明细；
  audit 4/2 → 7/1、improved 按公式为 true；版本 12/13/14；spent 68；claims 合成声明。

## 10. 诚实边界（未实现 / 不宣称）

- **不是 RSI 成果**：固定合成数据的 4 轮演示只验证 Harness 试验协议。final_audit.improved=true
  只对这个固定夹具与这一条预装规则序列成立，不证明泛化、持续自我改进、真实任务收益或
  递归改进能力。
- **只评分 pinned program 版本**（预装的不同 program id/version 简单阈值规则）。不评分模型
  质量、prompt 编辑或 Trigger leaf 质量；没有 LLM/provider/网络/麦克风调用，也不使用默认
  features（--no-default-features，无 sqlite/provider）。模型/Trigger 质量要做需另设可按请求
  分支的假 transport 与客观 leaf→outcome 评分，不在本例。
- **不是同 id 运行时修订**：每个候选是独立预装 program id + version pin；“回滚”是更高
  ConfigVersion 前向写回旧配置内容，版本号不回退。没有运行时注册新版本、代码生成或
  通用评估执行器/跨进程重启/多租户候选管理（那需要新 core 设计，此例不改 core）。
- **预算只是合成单位**“被准入的测量调用”。不估算 token、美元、CPU、延迟或墙钟；不是
  docs/BUDGET.md 的上下文 token 预算，也不新增 core 预算 API。确认/审计调用同样计 1。
- **生成器不读留出只是同进程结构纪律 + 反事实测试**，不是安全隔离/沙箱；不能防止被篡改的
  代码或评分者自己作弊。`--verify-report` 只针对规范 fixture 与规范检测器，故障注入/翻转
  标签的报告不在其保证范围；verify 自身不重跑程序，只由明细与已安装规则复算。
- **回滚仅恢复配置**，不撤销已发生的物理/外部副作用；本例只有合成测量调用，没有需撤销的
  外部效果。默认审计会为路由做两次前向编辑；最终 active 是审计后的 champion 状态。
- 超时/未 settle 的线程清理是测试里再 drive 等待收尾；真实产品宿主仍需要更完整的工作
  清理与持久审计。`Interference::ExternalEditBeforeRollback` 只是测试用故障注入，不是 API。
- 默认 budget=88 = 4×18 + 16 依赖本夹具规模（cal 4、gate 片 4、audit 8 与 max_rounds=4）；
  数据集或轮数变化需要重算入口预算与预留。CLI 的 --verify-report 也只核对默认夹具。

## 11. 设计取舍与已知细节

- 相比旧 [evaluate_program_routes](../../kernel/examples/evaluate_program_routes.rs) 只做一轮：
  这里新增了校准驱动生成器、一次性配额片、总账本、回滚确认与停后审计；并把每条分数拆成
  per-case 证据，以便纯函数复算与篡改检测。
- gate 在“过校准门后才分配”的前提下还要测 champion，需要临时恢复旧配置再重选候选，
  所以一轮最多可能用 4 个 ConfigVersion（select / restore / reselect / rollback）。preflight
  因此要求后续 4 个版本存在；这与旧例“需要 1 个回滚后继”的精神相同但更宽。回滚确认成功
  才把 restore_confirmed 记 true；accept 的 confirm 是 candidate 的独立确认。
- 预算门槛 round_room ≥ 18 是按最坏情形保守预留；实际每轮可能少花（本文默认 17/17/9/9），
  所以 budget_exhausted_before_round 不一定意味着 spent==limit。
- 默认 cargo run 输出的 JSON 较宽（含每 case expected/alert 与 68 条 charge）；这是为了复算
  与审计，不是面向生成器的提示。生成器的输入类型只包含第 4 节所列字段。
