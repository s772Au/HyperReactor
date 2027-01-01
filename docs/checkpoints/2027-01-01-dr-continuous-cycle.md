# Dragonrange 连续回滚/重应用复核（2027-01-01）

## 结果

在 `dragonrange` 上从当前 PR #938 分支重新拉取并编译 `hr-host`，安装锁定的浏览器依赖后，使用资源槽 `deepseek-go-1` 完成了三周期连续复核。每个周期都经过 DeepSeek proposal capture、独立 evaluator 和 append-only apply。第 2、3 周期先回滚上一周期创建的候选，再重新应用成功。

完整收据是 `.orchestrator/evidence/deepseek-a4-hardening-cycle-1798790890352.json`。此前的基线哈希、缺少桥接夹具、旧 host 二进制和缺少浏览器依赖导致的失败，以及模型遗漏 `checks` 或 `input` 的失败，都保留在相邻收据中，没有被覆盖。

## 当前能力记录

DeepSeek Harness 智能体已经从受控协助推进到可以独立完成一个 bounded A4 任务的连续回滚/重应用链。它能够选择资源槽、调用 DeepSeek、捕获有界提案、运行独立检查、创建候选、回滚并重新应用，同时保留失败证据。

能力仍限定在 `docs/tasks/deepseek-a4/` 的 append-only 任务文件。模型不能修改源码、evaluator、权限或停止通道，也不能把一次 DR 复核外推为产品质量或设备动作保证。A4 继续标记为 MVP，治理 Issue #842 保持开放。

## 主线收敛说明

PR #938 以当前 `main` 为基线，`behind_by=0` 且 `mergeable=true`。为消除跨平台分叉，补回 evaluator 引用的 A3 基线、规范化 CRLF/LF 基线哈希，并在当前 host 主线加入显式有界 `--capture-model-text` 诊断接口。该接口只在明确传入路径时写 capture 文件，正常日志与审计仍不保存模型正文。

