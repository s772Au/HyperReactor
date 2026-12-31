# 公开实验记录

这里只登记可公开复现的元数据。私有权重、密钥、原始音频和设备登录信息不进入仓库。

## GPUHub text-audio fast path

- 跟踪：Issue #727
- 当前状态：未完成
- 必须记录：`main` SHA、Python/PyTorch/CUDA/驱动版本、种子、可见 GPU、命令、开始和结束时间、日志路径、checkpoint 路径、停止条件
- 固定夹具：文字意图、打断、改口、回执顺序和重放确定性
- 比较项：规则 fast path 与最小有用模型的时延、拒绝正确性、打断正确性和重放确定性
- 边界：实验结果不能宣称真实 ASR 准确率，也不能替代 Trigger 权限或第二套任务管理源

## 真实平台验收

真实麦克风、实时 ASR、Windows x64、AppContainer 正向路径和真实供应商调用在取得可复现环境与授权前保持 `NOT TESTED` 或 `BLOCKED`。
