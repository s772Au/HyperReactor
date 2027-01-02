# 主动观察（已退役）

本文件原先描述的独立核心工具 `view` 与 `view.*` 配置已移除。

模型的观察方式由 Trigger 的预输入配置决定：`input.blocks` 与 `capture.feeds` 支持 ROI、时间窗、帧率、预卷和九种编码，并可在获得授权时通过通用 Trigger 配置编辑更新。内核不再提供独立的 `view` 工具，也不保留临时的下一轮视图预约、TTL 或纯观察熔断语义。

- 图像编码：[ENCODINGS.md](ENCODINGS.md)
- Trigger 契约：[CONTRACT.md](CONTRACT.md)
- 架构：[ARCHITECTURE.md](ARCHITECTURE.md)

历史说明：2026-12-20 的 G-17/G-20 工程提案曾引入独立 `view` 核心工具；2027-01-02 的设计决定将其移除，观察统一回到 Trigger 预输入配置。历史检查点与工程决议保留原文，不在本文重写。
