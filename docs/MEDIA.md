# Media

## 变化驱动本地采集（P07/G-18）

`frame_change` 的 watcher 复用 Bridge capture 的 ROI：`browser-host` 构建向正式 adapter 请求 JPEG q100，并在宿主有界解码为 RGBA8（有损显示像素、非 bit-exact raw，raw/JPEG 双字节预算与拒绝原因见 CHANGE.md/CONFIG.md）；raw 设备/单测路径仍接受 raw RGBA8。只在本地比较像素并投递统一 `Event::FrameChange`；`PreparedBlock`/编码仍走既有 PreRoll/FramePool 路径。算法常量、有界帧缓冲、权限/切镜/锚点及未闭项见 [CHANGE.md](CHANGE.md)。

Browser adapter 的 scene title/DOM revision 信号在 `hr-isolated` isolated world 私有闭包产生，页面 main world 无 `__hrSignal`/`__hrDomPending`/`__hrDomEpoch` 可写入口；title shadow/synthetic focus/伪造 signal 不能消费 revision credit，快照 epoch 过期即重读，批次凭证仅匹配精确 debounced DOM epoch。详见 ADAPTER-PROTOCOL.md 与 SECURITY.md §13。
