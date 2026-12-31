# 当前主线

更新时间：2026-12-31 19:42 UTC
核验基线：`origin/main` `19690fe1e5862337fbbb63fde194850d83573c3c`

## 已核验完成

- 语音桥接 S1/S2 已由 PR #712 合入。`program_voice_indication` 和 `stage_program_audio` 都有帧证据、停止锁存、停止订阅者和 `intent.refused` 门禁。
- Win32 Token 布局 S3 已由 `dd206f2e` 覆盖未对齐读取、x86/x64 布局、截断和溢出。
- JPEG 尺寸和 RGBA 输出上限 S7 已由 `a0d21105` 覆盖，边长上限为 8192，输出上限为 64 MiB。
- 审批撤销 S5 已取消已准入的高风险宏 token，并有持久化和工作流回归。
- SSE 的 pending、BOM、多行 data 和数据上限边界，以及 Win32 `STILL_ACTIVE` 判定，当前主线已有对应实现和测试。
- #470、#712 和 Unix adapter lifecycle #779 已合入。它们不能再次作为开放缺口处理。

## 当前未闭合

| 项目 | 状态 | 证据或下一步 |
|---|---|---|
| 请求缓存长跑内存上限 | PR #786 待 CI/复核 | `AssemblyCache` 已有条目数、字节数、LRU 和回归，合入后刷新此行 |
| Firefox Host → Windows Job | typed refusal 已交付，E2E 仍阻断 | PR #759 在 Host spawn 前返回 `capability_unavailable: firefox_host_job`，保留 Job teardown。正式 Host→Firefox 全链路仍待真实验收 |
| AppContainer ACL 生命周期 | 需要设计后处理 | Issue #738。必须先确定只允许宿主拥有的临时目录，或按唯一 SID 记录并撤销，不能盲目恢复整个 DACL |
| 审计归因和恢复组合 | 未闭合 | Issue #10。需要 effects、round、receipt 的可追溯关联及 pending/uncertain 进程退出回归 |
| Debian x86-64 基线 | 未提供 | Issue #481。只做公开环境和构建测试记录，不调用付费供应商 |
| Phase 2 决策 | 等产品或安全取舍 | Issue #493 的 D-01 到 D-05 未自动替用户决定 |
| GPUHub 文字/音频 fast path | 规则基线与失败模型 A/B 已记录 | Issue #727 的公开评论和 PR #748/#755 记录双槽位、固定种子、夹具、延迟、回执/打断/改口和停止条件。小模型未改善，未晋级，不宣称真实 ASR |
| 性能 PR #780–#782、#784、#787 | CI/独立复核进行中 | #780 已重放到 `19690fe1`，其余旧 base 需重放后才能合入 |
| 真实麦克风、实时 ASR、真人重叠、跨进程 sidecar | 未验证 | 不把离线 RIFF/WAVE 和合成回放写成真实验收 |
| 真实供应商、真实 AppContainer 正向验收、x64 部署 | 未验证或受资源阻断 | 没有授权和可复现环境时保持 `NOT TESTED` 或 `BLOCKED` |

## 下一次复核点

1. 用 `git fetch origin --prune` 更新基线并检查 #717、#738、#10、#481、#493、#727。
2. 对本协作区的每个代码任务执行 `git diff --check`、定向测试和独立复核。
3. 只有在 PR 基线为当前 `main`、CI 通过、共享文件边界清楚时才进入 `MERGE_QUEUE.md` 的候选区。
