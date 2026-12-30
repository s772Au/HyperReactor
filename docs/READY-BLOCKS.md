# 就绪块与就绪块存储（T-READY，P1-F）

本文说明 `kernel/src/media/ready.rs`：预卷把一个 Feed 的像素编码完之后，把结果做成可以直接写进请求的不可变共享块，并按完整隔离键有界地存放。配套测试是 `kernel/tests/media_ready.rs`，基准是 `kernel/examples/bench_ready.rs`。

存储只做四件事：按完整隔离键存放、内存有界、按原因失效、告诉调用方某个键是否已经在里面。它**不编码、不采集、不取样、不碰设备、不读时钟、不判定谁有权看**。时间、几何、读者名单都由调用方给；存储只核对读者是否在块的名单上。

接入预卷与请求组装由宿主核心负责人完成，本文第 7 节是接入指南。T-READY 没有改 `kernel/src/host/**`、编码算法和时间轴。P1-F 已把第 7 节接进宿主，**部分落实**：7.5 的 `take` 几何失效已接，7.6 的拒收处理与 7.7 的 `contains` 跳过编码没有接，未接项与后果见 7.8。

## 1. 块（`ReadyBlock`）

一个块 = 一份共享的不可变负载 + 它是怎么来的。

| 字段 | 类型 | 含义 |
|---|---|---|
| `key` | `ReadyKey` | 完整隔离键，见第 2 节 |
| `kind` | `FrameKind` | `Planned`（历史窗口的计划帧）或 `Latest`（最新帧），见第 3 节 |
| `payload` | `Payload` | `Jpeg(Arc<[u8]>)`：JPEG 字节；`Field(Arc<str>)`：已经编码好、可直接写进请求的字段（如 `data:image/jpeg;base64,…`） |
| `readers` | `Vec<Handle>` | 授权范围：可读这个块的句柄集合，去重 |
| `captured_us` | `u64` | 块内最新一帧的采集时刻（调用方的单调微秒） |
| `deadline_us` | `u64` | 块所服务的窗口锚点（触发期限） |
| `encoder_version` | `u32` | 产出负载的编码器版本 |

- **不可变**：字段私有，只有访问器，没有修改方法。构造后不能变。
- **共享**：读者拿到的是 `Arc<ReadyBlock>`，负载是 `Arc<[u8]>` 或 `Arc<str>`。命中时只增加引用计数，不复制字节。`Payload::jpeg_arc()` / `Payload::field_arc()` 交出共享缓冲区本身，`Payload::jpeg()` / `Payload::field()` 交出切片。
- **构造校验**：`ReadyBlock::new` 拒绝空负载（`BlockError::EmptyPayload`）和没有读者的块（`BlockError::NoReaders`）。读者集合去重，顺序保持传入顺序。
- **占用**：`footprint()` = 负载字节 + 块结构本身 + Feed id 字节 + 读者列表。存储另加每块固定开销 `ReadyStore::ENTRY_OVERHEAD`。

## 2. 隔离键（`ReadyKey`）

九个字段全部相等才是同一个块：

| 字段 | 含义 |
|---|---|
| `trigger` | Trigger 句柄 |
| `version` | 该 Trigger 的配置版本 |
| `feed_id` | `capture.feeds[i].id`（`Arc<str>`，查找时不需要复制字符串） |
| `frame_generation` | 帧代：块所编码的帧集合的代号 |
| `geometry` | 块显示的像素，见下 |
| `format` | `capture.feeds[i].formats` 里的编码名（`media::timeline::Format`） |
| `quality` | 实际传给编码器的质量：计划快照里的声明 `capture.feeds[i].quality`（默认 90；由 formal config → resolve → 该 feed 的 `FeedSnapshot.spec.quality` → `EncodeTask.quality`/`PreparedBlock.quality` 贯穿）；不再用 `host.config.device.capture_quality` 做 Trigger 采集编码。`device.capture_quality` 仍是设备 `capture` 请求的 JPEG 质量（及 view 合成 feed 的固定 quality）；`capture.feeds[i].quality` 不改变设备请求 quality。quality 决定量化表，JPEG 统一采用编码器的标准 4:2:0 色度布局 `F_2_2`（q<90 原本如此，q>=90 也不再切到更慢的 4:4:4）。多个 feed 各自以自己的 quality 编、各自进键，互不串用；改声明 quality 是配置替换（新 version + `Invalidation::Version` 丢旧版块），不是原地改键。`ReadyBlock.encoder_version`（当前 `ENCODER_VERSION=2`）只是负载来源元数据：不在 `ReadyKey` 中，`ReadyStore` 的 insert/get/is_stale 不读它，也不按它失效；ReadyStore 是单个 Host 的进程内内存，新 Host/重启自然为空，单进程内编译期常量不会混用旧布局，运行中无旧块迁移 |
| `scene` | 帧所属的场景代际 |
| `interaction` | `glyph` 图**可见时间窗内**交互事件的指纹（`interaction_fingerprint(events, last_frame_captured_us)`）；窗外旧/未来事件不参与。空可见集、其它格式或无事件 glyph 为 0；只写 `glyph` 的块用指纹，非 glyph 格式保持 0，因此不改变 raw/flow 等格式的命中率 |

- **帧代**：`frame_generation(ids)`。单帧就是它的时间轴帧 id；多帧编码把帧数与全部传入 id 按顺序混成一个 64 位值（各编码实际使用的帧数见 [ENCODINGS.md](ENCODINGS.md) 0.3：flow 用最后 2 帧，rgb 取首/中/末，trail 用最后 3 帧，grid 用 4 帧，rank 用最后 T 帧，slit、boxes 用全部帧），所以只有传入 `ids` 的帧集合与顺序完全相同才同代。
- **几何**（`Geometry`）：`region`（物理像素区域，半开区间）、`origin_dev`、`scale`、`dpr`、`size`（图像像素尺寸）。五个字段都进键。`dpr` 用 `Dpr` 包装，只接受有限且大于 0 的值，按位比较，不因取整合并两次采集。存储只比较这些值，不从其中几个推另一个。
- **键只在一个地方构造**：`ReadyKey` 的字段公开，没有构造函数。写入侧与查找侧各写一个字面量时，编译器只保证九个字段齐全，不保证取值来源一致；两边一旦不同，命中率就是零。宿主用同一个 `key_of`（第 7.1 节）构造各处的键。
- **交互事件进键（W4.6/r2）**：`glyph` 编码读 `request.events`；宿主从预卷计划与设备 `user_input`／语音事件生成它们，并先按最后一帧 `captured_us` 与 `glyph.window_ms`（默认 1 s）筛出编码器可见的事件，再由 `interaction_generation(visible_events)` 混合 kind、at_us、坐标、文本与直到时刻（空可见集返回 0）。块的 `PreparedBlock.interaction` 就是编码任务烘入的同一指纹，查找用 `key_of(block, …)` 取它；不同叠加层不共享 URL，无事件 glyph 不复用有事件 URL，窗外旧事件也不会造成无谓 miss。`EncodeParams` 与 `detail` 仍不在键里（宿主传 `EncodeParams::default()`；改设备级 `capture_quality` 不换 `version`，且它已不决定 Trigger 采集图的编码质量）；Feed 的声明 `quality` 进 `ReadyKey.quality`，其配置修改走新 `version` 与 §7.5 的 `Invalidation::Version` 丢弃旧块。
- **不做包含判断**：存储只做完全相等的比较。更大的区域不会被交给更小区域的读者；重叠区域也不共享。要判断包含关系，调用方用 `Region` 自己判断。
- **几何未知的块不进共享存储**：键要求几何。设备没有报告几何的帧，留在宿主自己的保留区域。

## 3. 计划帧与最新帧

两个池，键类型相同，物理上分开：

| | 计划帧 `Planned` | 最新帧 `Latest` |
|---|---|---|
| 窗口 | `at_ms`、`range_ms`、`preroll_ms` | `latest` |
| 池 | 共享池 | 私有池 |
| `contains(key)` | 能看到 | 看不到（用 `contains_latest`） |
| `get(key, reader)` | 读者在名单上即可，**可以是别的句柄** | `get_latest`：只有键里的 Trigger，且在名单上 |

最新帧块只在键完全相同、读者就是键里的 Trigger 且在名单上时才交出；名单里即使写了别的句柄也不会给。两种块在同一个键下可以同时存在，`get` 只看共享池。

## 4. 存储接口（`ReadyStore`）

`ReadyStore::new(capacity_bytes)` 是一个普通值，不带内部线程同步；由宿主线程独占，或放进 `Mutex`。

| 接口 | 行为 |
|---|---|
| `contains(&key) -> bool` | 共享池里有没有这个键。**调用方据此跳过编码**。只查询，不改变淘汰顺序 |
| `contains_latest(&key) -> bool` | 私有池里有没有这个键 |
| `insert(block) -> Result<(), InsertError>` | 放进块所属的池。放不下时按 LRU 淘汰；放不进就显式拒绝并给原因，见第 6 节 |
| `get(&key, reader) -> Option<Arc<ReadyBlock>>` | 共享池命中即返回共享块，不复制。没有这个键返回 `None`；有这个键但读者不在名单上，也返回 `None`。命中会把块置为最近使用 |
| `get_latest(&key, reader)` | 私有池的对应操作，读者必须是键里的 Trigger |
| `invalidate(reason) -> usize` | 丢弃失效的块，返回丢弃数，见第 5 节 |
| `stats() -> Stats` | 字节数、块数、命中 / 未命中、淘汰数等 |

`Stats`：`blocks`、`planned_blocks`、`latest_blocks`、`bytes`（计费字节）、`payload_bytes`（仅负载）、`capacity_bytes`、`hits`、`misses`、`denied`、`evictions`、`rejected`、`invalidated`。`hits + misses` 等于 `contains`、`contains_latest`、`get`、`get_latest` 的调用总数；`denied` 是"有块但读者不在名单上"的次数，是 `misses` 的子集。被拒的读不改变任何状态。

## 5. 失效

`invalidate` 对两个池同时生效。语义都是"保留仍然有效的，丢弃其余"：

| `Invalidation` | 丢弃 |
|---|---|
| `Scene { scene }` | 场景代际不是 `scene` 的全部块 |
| `Version { trigger, version }` | 该 Trigger 中配置版本不是 `version` 的块；别的 Trigger 不动 |
| `Roi { trigger, feed_id, geometry }` | 该 Trigger 的该 Feed 中几何不是 `geometry` 的块；同一 Trigger 的其它 Feed 和别的 Trigger 不动 |
| `Format { trigger, feed_id, formats, quality }` | 该 Trigger 的该 Feed 中格式不在 `formats` 里或质量不是 `quality` 的块；同一 Trigger 的其它 Feed 和别的 Trigger 不动 |
| `Revoked { reader }` | 读者名单里有 `reader` 的全部块（不保留给名单里的其余读者） |
| `Expired { now_us }` | `deadline_us < now_us` 的块 |
| `All` | 全部块（紧停、编码器升级） |

配置版本是 Trigger 级的，所以 `Version` 按 Trigger 失效；几何和格式是 Feed 级的，所以 `Roi` 与 `Format` 按（Trigger，Feed）失效。撤权选择"整块丢弃"而不是"从名单里删掉一个读者"，是因为块不可变，而且宁可多编码一次也不让撤权后的读者再拿到旧块。存储不提供按编码器版本的失效；编码器升级用 `All`。`ENCODER_VERSION` 只是 `ReadyBlock.encoder_version` 的来源标注，不是运行中失效机制；`ReadyStore` 是单个 Host 进程内的易失内存，新 Host/重启后的新二进制自然空，单进程内不会同时存在两个编译期编码布局。

## 6. 内存上界与淘汰

- **计费**：`bytes` = 每块的 `footprint()`（负载 + 块结构 + Feed id + 读者列表）+ 每块 `ENTRY_OVERHEAD`（哈希表里的键与槽位、淘汰索引项、两层 `Arc` 头）。
- **没有计入的**：哈希表的空闲槽位、淘汰索引的节点、读者列表的容量余量、Feed id 的 `Arc` 头。上界约束的是计费字节。复核用计数分配器实测（每块 2 个读者，修正前的口径）：145 000 字节负载、64 块时，实际堆比计费多 0.16%；1 字节负载时实际占用是计费的 1.2–1.65 倍。本节已把哈希表里的键副本（`size_of::<ReadyKey>()`，120 字节）计入 `ENTRY_OVERHEAD`；修正后基准里每块计费 510 字节。
- **淘汰**：`insert` 放不下时，从两个池里按"最久没有被 `get` 读到"顺序淘汰，直到放得下。`contains` 不算读。淘汰出去的块如果还有读者持有 `Arc`，读者手里的块仍然完整可读。
- **显式拒绝**：单块本身超过上界时返回 `Err(InsertError::OverCapacity { needed, capacity })`，**不先淘汰任何块**；键已经在池里时返回 `Err(InsertError::DuplicateKey)`，已存的块不动。两种拒绝都计入 `rejected`，块交还给调用方，不静默丢弃。
- **过载降级**：调用方收到 `OverCapacity` 后走现场取样与有时限的独立编码队列，并发事件说明字节数与上界。

## 7. 接入指南

行号对应合并后的 main `94146ce`（宿主文件与基线 `5d5fa6a` 相同）。宿主现状：预卷在编码池线程上产出 `EncodedImage`（RGBA 像素），触发后由宿主线程在 `host/mod.rs` 的 `image_url`（第 1907–1913 行）里做 `encode_jpeg` + `base64_encode`；`host/assembly.rs` 再把 URL 复制两次（第 457 行 `image.url.clone()`、第 788 行 `to_owned()`），再经 `serde_json::Value`（第 754 行）序列化。

### 7.1 键的几何必须与预卷实际取样用的几何一致

预卷取样时把 `spec.roi` 换成设备报告的区域（`preroll.rs` 第 843–877 行），帧的几何也是设备报告的区域（第 1119–1141 行）。触发侧如果用计划时的快照（请求区域）自己再取样一次，小数 dpr 或 CSS 缩放下选到的帧 id 与预卷不同，键不匹配，命中率是零（不会给错块，只是白做）。

所以键的每个部分都取自预卷已经准备好的块，不另算。宿主只写一个 `key_of`：

```rust
/// The one place a key is built. `report` is what the device reported about
/// the first frame of the block; `format` is one name of `block.formats`;
/// `quality` is the value that was passed to `encode_jpeg`.
fn key_of(block: &PreparedBlock, report: &FrameGeometry, format: &str, quality: u8) -> Option<ReadyKey> {
    Some(ReadyKey {
        trigger: block.trigger,
        version: block.version,
        feed_id: Arc::from(block.feed_id.as_str()),
        frame_generation: frame_generation(&block.frames),
        geometry: Geometry::new(
            Region::from(report.region),
            report.origin_dev,
            match report.scale {
                AdapterScale::Device => Scale::Device,
                AdapterScale::Css => Scale::Css,
            },
            Dpr::new(report.dpr)?,
            report.size,
        ),
        format: timeline::Format::from_str(format).ok()?,
        quality,
        scene: block.scene_generation,
        interaction: block.interaction,
    })
}
```

- `report` 取 `preroll.frame_geometry(*block.frames.first()?)`（第 575 行）。块的 `geometry`、`dpr`、`scale` 就是这一帧的报告（第 908–930 行），`origin_dev` 与 `size` 也只能从这里拿。
- 编码前（`submit`，第 812–965 行）还没有 `PreparedBlock`：用同一个函数从刚构造的 `EncodeJob` 取同样的值——`key.trigger`、`key.version`、`feed_id`、`frames` 的 id、`scene_generation`，几何取该块第一帧的报告。
- `contains`、`insert`、`get` 三处都用它。命中就不提交编码任务；触发时 `take` 到块之后用它 `get`。

### 7.2 预卷在编码池里产出 `ReadyBlock`

在 `run(job)`（第 328–405 行）里，`media::encode::encode` 成功之后、仍在 `hr-encode-*` 线程上，接着做 JPEG 与 Base64，把结果包成块。`run` 返回 `EncodeResult` 而不是 `Result`，所以用一个返回 `Result` 的辅助函数，`Err` 写进 `EncodeResult.error`：

```rust
fn ready_block(
    key: &BlockKey,            // trigger, version, deadline_us
    feed_id: &str,
    ids: &[u64],               // frame ids, oldest first
    report: &FrameGeometry,    // the device report of the first frame
    image: &EncodedImage,
    format: Encoding,          // media::encode::Encoding
    quality: u8,               // the value passed to encode_jpeg
    scene_generation: u64,
    captured_us: u64,          // frames.last().map(|frame| frame.captured_us)
) -> Result<ReadyBlock, String> {
    let jpeg = media::codec::encode_jpeg(&image.pixels, image.width, image.height, quality)
        .map_err(|cause| format!("{cause:?}"))?;
    let url = format!("data:image/jpeg;base64,{}", crate::adapter::base64_encode(&jpeg));
    let geometry = Geometry::new(
        Region::from(report.region),
        report.origin_dev,
        match report.scale {
            AdapterScale::Device => Scale::Device,
            AdapterScale::Css => Scale::Css,
        },
        Dpr::new(report.dpr).ok_or("the device reported no usable dpr")?,
        report.size,
    );
    // `run` works with `media::encode::Encoding`; the key names the format.
    let format = timeline::Format::from_str(format.name())
        .map_err(|_| format!("unknown format {}", format.name()))?;
    ReadyBlock::new(
        ReadyKey {
            trigger: key.trigger,
            version: key.version,
            feed_id: Arc::from(feed_id),
            frame_generation: frame_generation(ids),
            geometry,
            format,
            quality,
            scene: scene_generation,
            interaction,
        },
        FrameKind::Planned,
        Payload::Field(Arc::from(url)),
        [key.trigger],
        captured_us,
        key.deadline_us,
        ENCODER_VERSION,
    )
    .map_err(|cause| cause.to_string())
}
```

- `quality` 是实际传给 `encode_jpeg` 的值：计划快照的声明 `capture.feeds[i].quality`（view 合成 feed 的 snapshot 例外地取 host 的 `device.capture_quality`，见 ACTIVE-VISION）；`PreparedBlock.quality` 携带同一个值，`key_of(block, …, block.quality)` 和回退的 `image_url(image, block.quality)` 都读它，不再从 device 全局值推。
- 现在的 `EncodeJob` 只带 `geometry`、`dpr`、`scale`，没有 `origin_dev` 与 `size`；接入时要把 `Slot.report`（`FrameGeometry`）一并传进编码任务。`geometry: None`（设备没有报告几何）的块不进存储，留在宿主自己的保留区域。
- 传输层若直接收字节，用 `Payload::Jpeg(Arc<[u8]>)`，其余不变。编码器版本号由宿主维护，编码算法或参数变化时加一。

### 7.3 `contains` 的用法与重复键

- 命中：不提交编码任务，触发时直接 `get`。
- 未命中：提交编码池，产出块后 `insert`。
- `contains` 不检查读者。`contains` 为真而 `get` 因读者不在名单返回 `None` 时，调用方回退现场取样。
- 编码在池线程上，`contains` 与 `insert` 之间隔着异步编码，同一把锁挡不住两个任务产出同一个键。真正的保障是 `DuplicateKey`：第二个块被拒绝时键下已经有块，`get` 现有块即可，不是丢帧。

### 7.4 组装侧引用

```rust
if let Some(block) = store.get(&key, trigger) {
    let url: &str = block.payload().field().expect("a field block");
    // 直接写出 url；不调用 image_url，不重新编码
}
```

- **不重新编码**：命中后不再调用 `image_url`。未命中（没有块、过期、撤权、场景变化）时走现有的现场取样路径，行为不变。
- **不 clone Base64**：块这一侧已经零拷贝（`get` 返回 `Arc`，负载是 `Arc<str>`）。要真正不复制，宿主还要改三处：`assembly::PreparedImage.url` 从 `String` 换成 `Arc<str>` 或 `Arc<ReadyBlock>`；`assemble` 与 `suffix_parts` 不再 `clone` / `to_owned`；请求体不再把 URL 放进 `serde_json::Value`（`Value::String` 必须拥有字符串），而是把已序列化的图块作为不可变分段交给传输层。第三处属于 P1-G。
- **取块语义**：现在 `PreRoll::take` 取走（移除）块。存储是"命中即引用"，块留在存储里供同键的后续轮次复用，由 LRU 与失效回收。

### 7.5 失效与清理的接线

| 宿主事件 | 现有位置 | 存储调用 |
|---|---|---|
| 场景代际变化 | `host/mod.rs::on_scene_changed`（第 1437–1440 行） | `invalidate(Scene { scene: generation })` |
| 配置版本变化 | `drain_config_events` 的 `Edited` / `Retargeted` 分支（第 1865–1873 行） | `invalidate(Version { trigger, version })` |
| Trigger 失去 VIEW | `drain_config_events` 的 `Revoked` 分支（第 1882–1897 行） | `invalidate(Revoked { reader: trigger })` |
| 几何变化 | `take` / `finish` 的 `geometry changed` 分支 | `invalidate(Roi { trigger, feed_id, geometry })` |
| Feed 格式或声明 `quality` 变化 | 配置替换（新 version）→ `Edited` 事件 | `invalidate(Version { trigger, version })`（该 Trigger 的旧版块全部丢弃；`Format` 变体保留但没有单独调用点） |
| 设备级 `capture_quality` 变化 | 宿主配置替换（非运行时接口） | 影响设备 `capture` 请求和 view 合成 feed 的 snapshot；不再改变普通 capture feed 的主机 JPEG 质量；`All` 仅紧停/清空用 |
| 每步清理 | `PreRoll` 的保留窗口回收（第 545–549 行） | `invalidate(Expired { now_us: now.saturating_sub(retention) })` |
| 紧停 | `PreRoll::clear()` | `invalidate(All)` |

- **撤权不能只挂在 `take`**：`PreRoll::take` 的 `view revoked` 分支（第 1310–1319 行）只在触发时经过。存储里的块跨轮次留存，Trigger 失去 VIEW 后若不再触发，`take` 不会被调用，块要等过期或 LRU 才消失。所以挂在宿主观察到授权变化的地方（`drain_config_events`），`Expired` 兜底。
- **`Expired` 的 `now_us`**：它丢的是 `deadline_us < now_us` 的块。传 `now` 会在期限一到就丢，晚一步或被准入拒绝后重试的轮次取不到；`PreRoll` 的保留条件是 `deadline_us + retention >= now`，所以传 `now.saturating_sub(retention)`。

### 7.6 拒收怎么处理

- `DuplicateKey`：键下已经有块。`get` 现有块，不是丢帧。
- `OverCapacity`：走现场取样与有时限的独立编码队列，发 `frame.dropped`（reason 写明字节数与上界）。

### 7.7 接入时要改的宿主位置

| 位置 | 改动 |
|---|---|
| `preroll.rs::submit`（第 812–965 行） | 用 `key_of` 与 `contains` 判断是否提交编码任务 |
| `preroll.rs::run`（第 328–405 行） | 编码后用 `ready_block` 产出 `ReadyBlock` |
| `EncodeJob` / `EncodeResult` / `PreparedBlock` | 带上第一帧的 `FrameGeometry` 和 `ReadyBlock` |
| `preroll.rs::finish`（第 967–1076 行） | `insert`；按第 7.6 节处理两种拒收 |
| `mod.rs::deliver_prepared`（第 1449–1541 行） | `take` 后用 `key_of` 与 `get` 取引用，不再调用 `image_url` |
| `mod.rs::drain_config_events`（第 1820–1901 行） | 版本变化、撤权时 `invalidate` |
| `assembly.rs` | 引用 `Arc<ReadyBlock>`；彻底不复制需要 P1-G |

### 7.8 宿主已接入的接线（P1-F）

- **时序**：`preroll.rs::poll` 在块的窗口内全部时刻结算后立即提交编码，不再等 `now >= deadline`；`submit` 用时间轴的准备期取样 `select_prepared`（`docs/TIMELINE.md` 4.5）。`next_wake_us` 里“等期限”的那条唤醒随之删掉；编码结果到达时由编码池唤醒宿主。
- **键**：`preroll::key_of` 是宿主唯一构造键的地方，`preroll::key_of_parts` 给编码前的任务用同一组值。几何取自设备对块的第一帧的报告（`FrameGeometry`），不是计划时的请求区域。
- **产出**：编码池线程在 `media::encode::encode` 之后接着做 JPEG + Base64，包成 `ReadyBlock`（`Payload::Field`，读者是该 Trigger）；`finish` 在宿主线程上、`PreparedBlock` 通过全部校验后 `insert`。两种拒收都不发事件：`DuplicateKey` 表示键下已有块，`OverCapacity` 只是不进存储，块仍按现有路径交付。
- **取用**：`deliver_prepared` 在 `take` 到块之后按 `key_of` `get`；命中时直接用块里的 URL，不再调用 `image_url`；未命中（没有块、几何未知、撤权、场景变化）走现有路径。
- **失效**：场景代际变化（`invalidate`）、配置版本变化与 Trigger 被撤（`drain_config_events`）、读者失去 VIEW（`poll` 每步核对）、过期（`gc`，`now − retention`）、紧停（`clear`）各接一次 `invalidate`；几何不符在两处接 `Roi`：`take` 拒绝一个几何不符的块时按“请求期望的区域 + 设备报告的其余字段”失效，`finish` 的“geometry changed”按当前报告的几何失效。
- **没接的**：
  - `contains` 跳过重复编码：跳过编码就没有 `PreparedBlock` 可交付，要改 `take` 的语义。后果是同一帧集合被再次请求时编码池仍会再编一次（不在宿主线程上），不会产生错误图像。
  - `Format` 失效没有单独调用点：Feed 的 `formats` 或声明 `quality` 变化走配置替换（新 version），由 `Invalidation::Version` 整体丢弃旧版块覆盖；`All` 只用于紧停清理。设备级 `capture_quality` 不是运行时替换接口。
  - 两种拒收不发事件、也没有独立编码队列：`DuplicateKey` 表示键下已有块；`OverCapacity` 时块不进存储，交付时未命中，宿主线程按旧路径编码，延迟回到接入前，而且过载时命中率静默降为 0。默认 64 MB 容量下 1280×720 的块（约 0.65 MB）远小于容量，正常不会触发。
  - `take` 之后若块的第一帧已从时间轴淘汰，交付侧取不到设备报告，存储里有块也查不到键，回退到宿主线程编码。

## 8. 测试与基准

```text
cargo test  --offline --all-features --test media_ready
cargo run   --offline --release --all-features --example bench_ready
```

测试用一个计数的假编码器（`CountingEncoder`）和代替预卷编码池的 `Producer`，24 个用例覆盖：预热后 200 轮编码器调用为零且每轮拿到同一个 `Arc`；九个键字段（含 `interaction`）与五个几何字段逐一变化都不共享；同一帧集合的不同 glyph 叠加层互不复用；未获准的读者取不到且不改变任何状态；撤权、版本 / 场景 / ROI / 格式变化、过期、全部失效；版本变化不动别的 Trigger，几何与格式变化只到那一个 Feed；内存上界、LRU 顺序、`contains` 不算读；过载时显式拒绝；计划帧与最新帧分离。

基准（Release，`bench_ready`，骁龙 X Elite X1E78100，aarch64，Windows 11；8 个 Feed × 8 个帧代，每块负载 145 000 字节；同一次运行的输出，单位 µs）：

| 行 | 样本数 | P50 | P95 | P99 |
|---|---:|---:|---:|---:|
| `timer/empty` | 20 000 | 0.100 | 0.200 | 0.200 |
| `contains/hit` | 200 000 | 0.300 | 0.400 | 0.500 |
| `get/hit` | 200 000 | 0.600 | 1.000 | 2.000 |
| `get_latest/hit` | 200 000 | 0.600 | 1.100 | 2.100 |
| `insert/miss-full` | 20 000 | 1.700 | 3.600 | 12.800 |
| `insert/miss-empty` | 20 000 | 0.400 | 0.600 | 1.700 |

- `insert/miss-full` 是稳态：存储已满，每次插入淘汰最久未读的块并释放其负载。
- 内存：64 块，负载 9 280 000 字节，计费 9 312 640 字节（每块开销 510 字节），上界 9 312 640 字节。
- 计时器分辨率约 0.1 µs；亚微秒的数要连同 `timer/empty` 一起读。测量时其它任务在同一台机器上并行构建。
- 多次运行的波动：`get/hit` 的 P50 在 0.5–0.7 µs、P99 在 0.8–2.1 µs；`insert/miss-full` 的 P50 在 1.2–1.7 µs、P99 在 2.8–12.8 µs。最大值（单次几毫秒）是被抢占的样本，不作承诺。

## 9. 没做的项与已知限制

- 宿主已部分接入（7.8）：`contains` 跳过重复编码、`Format` 失效、拒收事件与独立编码队列仍未接。
- 存储不按编码器版本失效；编码器升级要调用 `invalidate(All)`。`ReadyBlock.encoder_version` 仅为来源元数据；ReadyStore 随 Host 进程内存在，新 Host/重启自然空，不存在运行中按版本迁移旧块的代码。
- 键含 glyph 的交互事件指纹（`interaction`），不含 `EncodeParams`、`detail`；`quality` 必须是实际传给编码器的值，设备级质量变化不换 `version`。
- 计费不含哈希表空闲槽位、淘汰索引节点、读者列表容量余量、Feed id 的 `Arc` 头；小负载下实际占用可达计费的 1.2–1.65 倍。
- 存储不判断区域包含关系，只做完全相等的比较。
- 基准是合成负载（固定长度的字符串），不是真实编码结果；没有测真实采集、真实 JPEG、真实传输。
