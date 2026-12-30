# 本地目标检测：CUDA-only SSDLite320 Python worker（第一阶段）+ 独立 Rust 薄桥（第二阶段）+ 真实 Host 测试内 operator 示例（第三阶段）

**Status: additive three-stage prototype on local branch `dsh/local-detector-prototype` (base `d159352a`, 本地后续 commit 未 push). 第一阶段（`c6d58eb1`）交付 Python worker + deterministic fake + tests + optional real-GPU evidence + manifest/NOTICE；第二阶段追加独立 Rust 薄桥 [local_detector.rs](../kernel/src/local_detector.rs) 与确定性/可选 GPU 测试（§9）；第三阶段只新增 [local_detector_operator.rs](../kernel/tests/local_detector_operator.rs) 的测试内真实 Host + Trigger + in-process Program 示例与 §10。生产代码仍未接 Host operator、未注册默认 Trigger、未默认启用、未写生产信号；示例 Program 只在测试 target 中；未修改任何 OCR/detector 生产源码或其它生产默认。**

本文件与 [tools/local_detector](../tools/local_detector/) 是独立实现，不是对 OCR worker/protocol 的改名复制：引擎是 torchvision SSDLite320，请求类型是 `detect`，结果是 `objects`（`label/label_id/confidence/bbox`），协议常量在 [detector_protocol.py](../tools/local_detector/detector_protocol.py) 并由真/假 worker 共用。目标受益者是希望在本机从变化帧获得有限、结构化“本地目标观察”而不把原始截图送到云端的用户；当前阶段只证明分析管线，不证明产品语义或真实 UI 精度。

## 1. 范围与文件

| 文件 | 作用 |
| --- | --- |
| [detector_worker.py](../tools/local_detector/detector_worker.py) | 真实 worker：CUDA-only SSDLite320，stdin/stdout JSONL；本地权重大小 + SHA-256 校验；显式失败；自测。 |
| [fake_detector_worker.py](../tools/local_detector/fake_detector_worker.py) | 纯 stdlib、无 torch/CUDA/Pillow、从不读取权重的确定性测试替身；同协议 + 测试钩子。 |
| [detector_protocol.py](../tools/local_detector/detector_protocol.py) | 纯 stdlib 协议常量、COCO 91 槽标签表、严格 JSON/header/image 校验、有界行读取。 |
| [make_fixture.py](../tools/local_detector/make_fixture.py) | Pillow 程序化 640×480 卡通图标场景，只在内存渲染；可写外部 scratch 便于目检。 |
| [collect_gpu_evidence.py](../tools/local_detector/collect_gpu_evidence.py) | 可选真 GPU 证据收集器：真实子进程协议流程 + 拒绝探针 + 脱敏 JSON。 |
| [_proc_harness.py](../tools/local_detector/_proc_harness.py) | 测试工具：子进程管道、stderr 排空、超时读取与清理（非生产代码）。 |
| [model-manifest.json](../tools/local_detector/model-manifest.json) | 固定模型身份、来源、字节数、SHA-256、许可、默认值、离线装载契约。 |
| [NOTICE](../tools/local_detector/NOTICE) | torchvision BSD-3-Clause 归属与权重来源声明。 |
| [test_detector_core.py](../tools/local_detector/test_detector_core.py) | 确定性 stdlib 单元测试：协议校验、富余行边界、归一化/过滤、mock 时钟 expiry、manifest/证据审计。 |
| [test_fake_detector_worker.py](../tools/local_detector/test_fake_detector_worker.py) | 确定性黑盒子进程测试：fake ready/多请求/恶意输入/过期/拒绝/echo poison/上限/隐私/生命周期。 |
| [test_real_detector_gpu.py](../tools/local_detector/test_real_detector_gpu.py) | 默认 skip 的可选真实 GPU 测试 + Pillow 场景重建测试。 |
| [local_detector.rs](../kernel/src/local_detector.rs) | 第二阶段独立 Rust 薄桥：单 worker 单在途 typed 传输、env 白名单、ready/response/object 校验、deadline/cancel kill+reap、脱敏 `signal_payload()`。 |
| [local_detector_bridge.rs](../kernel/tests/local_detector_bridge.rs) | Rust 确定性黑盒（真 Python `fake_detector_worker.py`）：21 测；无 GPU/网络/权重。 |
| [local_detector_env.rs](../kernel/tests/local_detector_env.rs) | 独立单测 target 的真实子进程环境 canary（`--dump-env`）。 |
| [local_detector_gpu.rs](../kernel/tests/local_detector_gpu.rs) | 默认 `#[ignore]` 的真实 GPU 桥 smoke：1 spawn + 2 detect，仅外部 env 提供 pinned weights 时运行；不提交图/权重。 |
| [local_detector_operator.rs](../kernel/tests/local_detector_operator.rs) | 第三阶段测试内真实 Host + Trigger + in-process Detector Program 示例（Body::Thread）：change_frame→DetectorWorker→detector.result / 脱敏 detector.failed / 权限·过期·scene generation·取消；11 个默认确定性测试 + 1 个 `#[ignore]` 真 GPU happy path；不改生产默认。 |
| [evidence/gpu-selftest-2026-12-30.json](../tools/local_detector/evidence/gpu-selftest-2026-12-30.json) | `--self-test --runs 6` 的脱敏实测 JSON（进程内协议处理路径）。 |
| [evidence/gpu-protocol-smoke-2026-12-30.json](../tools/local_detector/evidence/gpu-protocol-smoke-2026-12-30.json) | 真实子进程 JSONL 协议 + 8 个拒绝探针的脱敏实测 JSON。 |

### 第一阶段明确不做（部分已由第二阶段补上）

第一阶段当时不做截图/编码采集、不做 Host 信号/授权、不写 `detector.result` 信号、不做 Rust 桥/取消 kill/reap/超时、不做 env 白名单、不做 TTL 调度/常驻池/并发/批处理、不做第二模型（FRCNN 留作记录在案的备选）、不做 ONNX/CV2/Ultralytics/YOLO/AGPL、不做云端回退、不做 CPU 推理分支、不做框到点击坐标/DPI/窗口映射。**第二阶段（§9）补上了独立 Rust 薄桥、env 白名单、有界 startup/request deadline、取消与 kill/reap、response/object poison 和脱敏 `signal_payload()` 形状；仍未接 Host/Trigger/ProgramCtx、未写信号、未做权限/场景 generation/上层取消集成、未做采集/TTL 池/并发/批处理/第二模型/云端回退/CPU 分支。** 第一阶段唯一写入仓库的是 `tools/local_detector/**` 与 `docs/LOCAL-DETECTOR.md`；第二阶段只追加 `kernel/src/local_detector.rs`、`kernel/tests/local_detector_*.rs`、`kernel/src/lib.rs` 一行 `pub mod local_detector;`、fake 的默认关闭测试钩子以及本文档。**第三阶段（§10）只新增 `kernel/tests/local_detector_operator.rs` 并更新本文档：operator 是测试 target 内的 in-process Program 示例，不是生产注册/默认开启；未改 `kernel/src`、host/mod、triggers、OCR 或既有 detector 生产源码/用例逻辑。**

## 2. 模型、许可与离线装载

| 项目 | 固定值 |
| --- | --- |
| 引擎标识 | `ssdlite320_mobilenet_v3_large_coco_v1` |
| torchvision builder / weights enum | `torchvision.models.detection.ssdlite320_mobilenet_v3_large` / `SSDLite320_MobileNet_V3_Large_Weights.COCO_V1` |
| 文件名 | `ssdlite320_mobilenet_v3_large_coco-a79551df.pth` |
| 字节数 | `14,069,355`（13.418 MiB） |
| SHA-256 | `a79551df90c79834bcd3bb3845ef9d966b5449a3a9b2833ae8404778ca5d65d2` |
| 来源 URL | `https://download.pytorch.org/models/ssdlite320_mobilenet_v3_large_coco-a79551df.pth` |
| 许可 | torchvision BSD-3-Clause（Copyright (c) Soumith Chintala 2016）；全文见 [NOTICE](../tools/local_detector/NOTICE)；未做正式法务审查 |
| 训练来源 | COCO；只使用 torchvision 发布的权重，不下载、不分发 COCO 图片 |
| 标签表 | 91 槽 = 1 个 `__background__`（槽 0）+ 80 个有效 COCO 对象类 + 10 个 `N/A` 占位槽（12, 26, 29, 30, 45, 66, 68, 69, 71, 83）；`label_id` 用 torchvision 原始槽号（不是 0..79 连续下标） |

权重只在外部缓存（例如 `<external-cache>/torch/hub/checkpoints/<filename>`），**永不进入 git**。渲染的 PNG/RGBA 场景、缓存、raw 帧同样不入库；提交证据只有脱敏 JSON。预期 torchvision 元数据 mAP（COCO-val2017 box）21.3 仅用于说明模型选择，不是本原型的 UI 指标。

### 启动顺序（fail closed；不触网）

1. 校验 `--weights PATH` 是普通文件、大小精确等于 14,069,355，然后分块计算 SHA-256 等于固定值。缺失/非普通文件 → `model_missing`（exit 4）；大小或哈希不符 → `model_checksum_mismatch`（exit 4）。这些检查在任何 torch 导入/CUDA 初始化之前完成，缺失/截断/篡改探针实测约 0.1 s 返回（不含 interpreter 启动）。**不下载、不尝试其它文件、不改名查找。**
2. `import torch`；`torch.cuda.is_available()` 为 false → `cuda_unavailable`（exit 2）；设置设备/读取设备名与 `torch.cuda.mem_get_info`；若 free < budget → `vram_insufficient`（exit 3）。
3. `torch.cuda.set_per_process_memory_fraction(budget_bytes/total_bytes, device)` 为当前进程的 torch CUDA caching allocator 设硬上限。
4. 导入 torchvision/Pillow；确认运行时 `meta['categories']` 与内置 91 槽表完全一致（否则 `engine_metadata_mismatch` exit 4）；只读取 `COCO_V1.transforms()` 与元数据，不调用会取权重/下载的 `weights.get_state_dict` 或 builder 的默认参数。
5. `ssdlite320_mobilenet_v3_large(weights=None, weights_backbone=None)` 只构造架构（注意默认 `weights_backbone` 非 None 会走 ImageNet 下载；这里显式置 None）；随后 `torch.load(weights_path, map_location='cpu', weights_only=True)` → `load_state_dict(strict=True)` → `eval()` → `requires_grad_(False)` → `model.to(cuda:device_index)`。
6. 断言每个 parameter 和 buffer 都在请求的 CUDA 设备上；否则 `cpu_fallback_refused`（exit 7）。**没有 CPU 前向分支，也没有 OOM 后的 CPU 重试。**
7. 一次 320×320 纯灰 RGB 探针 forward（`torch.inference_mode`）作为 warmup；检查 allocator 的 peak/reserved 不超过 budget + 0.05 MiB，否则 `vram_budget_exceeded`（exit 5）；OOM → `cuda_oom`（exit 6）。
8. 输出 `ready`；之后同一进程顺序处理请求。

可选真实 GPU 测试 `test_offline_load_succeeds_with_downloaders_and_weights_loader_blocked` 在子进程中把 `torch.hub.load_state_dict_from_url`、`torch.hub.download_url_to_file`、`urllib.request.urlopen` 和 `WeightsEnum.get_state_dict` 全部替换为抛错桩，仍能严格装载成功且没有调用任何桩——证明本实现离线装载路径不使用 URL 或预训练权重枚举加载器。该测试不代替 OS 级断网；OS 级网络隔离未实现。

## 3. 协议（version 1）

### 3.1 启动参数、ready 与退出码

`python tools/local_detector/detector_worker.py --weights <PATH> --vram-budget-mib 512 --min-confidence 0.30 --max-objects 32 --max-frame-bytes 25165824 --device-index 0 [--self-test --runs N --out <scratch JSON>]`

默认值：`--vram-budget-mib 512`、`--min-confidence 0.30`、`--max-objects 32`（合法 1..256）、`--max-frame-bytes 25165824`（24 MiB；合法 1..67,108,864，即 4096×4096×4 上限）、`--device-index 0`；`--weights` 必填。`--min-confidence` 必须有限且在 [0,1]。`--self-test` 不进入服务循环：加载/warmup 后在进程内走 `handle_detect_request` 跑合成图并输出脱敏 `evidence` JSON；`--out` 仅写该脱敏 JSON 到外部 scratch，绝不写 raw/权重。

`ready` 一行（字段样例来自实测；数值会随机器/占用变化）：

```json
{"type":"ready","protocol":1,"engine":"ssdlite320_mobilenet_v3_large_coco_v1",
 "engine_version":"0.29.0.dev20260613+cu126","engine_dist_version":"0.27.0+cu126",
 "torch":"2.14.0.dev20260613+cu126","cuda":"12.6","python":"3.14.4",
 "device":"cuda:0","device_name":"NVIDIA GeForce RTX 4060 Laptop GPU",
 "model_filename":"ssdlite320_mobilenet_v3_large_coco-a79551df.pth",
 "model_sha256":"a79551df90c79834bcd3bb3845ef9d966b5449a3a9b2833ae8404778ca5d65d2",
 "weights_bytes":14069355,"model_license":"BSD-3-Clause",
 "vram":{"budget_mib":512,"allocated_mib":13.34,"reserved_mib":80.0,"peak_allocated_mib":42.76,
         "free_mib":7008.0,"total_mib":8187.5,"free_mib_before_load":7106.0},
 "load_ms":208.42,"warmup":{"runs":1,"width":320,"height":320,"ms":366.84},
 "classes_count":80,"min_confidence":0.3,"max_objects":32,"max_dim":4096,"max_frame_bytes":25165824,
 "network":"local_weights_only_downloads_disabled","cpu_fallback":false}
```

注意 `engine_version` 是运行时 `torchvision.__version__`，而 `engine_dist_version` 是 `importlib.metadata.version('torchvision')`；本机 dev 包二者不一致（0.29.0.dev… vs 0.27.0+cu126），两者都原样记录，不做归一化。`load_ms` 覆盖架构构造 + `torch.load`/state_dict/`to(cuda)`，不含 Python/torch 导入和 warmup；`warmup.ms` 是那次探针 forward；`vram.peak_allocated_mib` 是到 ready 为止（含 warmup）的 allocator 峰值，单请求的 peak 会在每次 inference 前 reset 后单独统计。`ready` 不包含权重路径、用户名或本地目录。

**Fatal startup error**（stdout 一行 `startup_error`，无 `ready`，随后非零退出）：

```json
{"type":"startup_error","protocol":1,"code":"model_checksum_mismatch","message":"weights file SHA-256 does not match the pinned torchvision checkpoint; refusing the file","details":{"phase":"weights_check","expected_bytes":14069355,"actual_bytes":14069355,"expected_sha256":"a795...65d2","actual_sha256":"a1b9...40df"},"cpu_fallback":false,"retry_local":false}
```

退出码/触发：

| exit | 代表 code | 触发 |
| ---: | --- | --- |
| 0 | — | `shutdown` 或 stdin EOF；`--self-test` 全部 ok |
| 1 | `bad_args` | 参数缺失/非法（含 argparse 错误也走 typed JSON） |
| 2 | `cuda_unavailable`（或 `torch_unavailable`） | torch 导入失败或 CUDA 不可用/隐藏/设备无效 |
| 3 | `vram_insufficient` | 加载前 free VRAM 小于声明 budget |
| 4 | `model_missing`、`model_checksum_mismatch`、`model_load_failed`、`engine_unavailable`、`engine_metadata_mismatch` | 本地权重缺失/大小或 SHA 不符/读取或 state_dict 装载失败；torchvision/Pillow 或标签元数据不一致 |
| 5 | `vram_budget_exceeded` | 加载/warmup 或 inference 后 allocator peak/reserved 超过声明 budget + 0.05 MiB（inference 时先发 refused 再以 5 退出） |
| 6 | `cuda_oom` | 加载/搬设备/warmup/inference 的 CUDA allocator OOM（inference 时先发 refused 再以 6 退出） |
| 7 | `cpu_fallback_refused`、`worker_internal`、`vram_budget_failed` | 设备断言失败或内部意外；inference 时先发 typed refused/最终 error 再以 7 退出 |

所有 startup error 均含 `protocol`、`code`、`message`、`details`、`cpu_fallback:false`、`retry_local:false`。错误文本有界（≤400 字符，启动参数错误 ≤240）、折叠换行、替换本地路径与长 token；绝不包含 raw 帧/base64/`--weights` 路径。

### 3.2 请求（每行一个 JSON 对象）

```json
{"type":"detect","request_id":"warm-0","generation":1,"expires_at_ms":1798631271077,
 "image":{"format":"rgba8","width":640,"height":480,"data":"<base64 RGBA8>"}}
```

严格规则（真假 worker 共用 [detector_protocol.py](../tools/local_detector/detector_protocol.py)）：

- stdin 按 UTF-8 JSON 逐行解析：拒绝重复对象键、`NaN`/`Infinity` 常量、非 UTF-8、非对象、未知/缺失 `type`。`type` 仅支持 `detect` 与 `shutdown`。
- `detect` 顶层必须**恰好**含 `type, request_id, generation, expires_at_ms, image`。`request_id` 必须是 1..64 个 ASCII `[A-Za-z0-9_.:-]`；`generation` 是整数（非 bool）0..2^63-1；`expires_at_ms` 是整数（非 bool）1..2^63-1。
- `image` 必须**恰好**含 `format, width, height, data`；`format` 必须为 `"rgba8"`；`width/height` 是整数（非 bool）1..4096；`width*height*4 > max_frame_bytes` → refused `frame_too_large`；否则 base64 字符串长度必须恰为 `4*ceil(width*height*4/3)`，`base64.b64decode(validate=True)` 后字节数必须恰为 `width*height*4`。不接受 RGB、带 alpha 合成、任意 base64 空白/非规范长度。
- 行预算是 `4*ceil(max_frame_bytes/3) + 4096` 字节。读取器每次最多缓冲预算+2 字节；无换行的超长行会被排空到换行/EOF 并回 `error` `line_too_large`，不会无限增长内存，下一行仍可正常解析。
- **expiry 是半开区间：`now_ms() >= expires_at_ms` 即过期。** 顺序：严格 header 校验 → 首次 expiry 检查（过期则不解码/不推断）→ image 校验与 base64 解码 → 推断前再次 expiry 检查 → 模型前向 → 推断后 expiry 检查。解码期间过期也归 `expired_before_inference`。
- alpha 被丢弃（`RGBA→RGB`，不与底色合成）；RGB 像素原样交给 torchvision 预处理（内部缩放 320×320 再映射回原图）。帧字节只在本地内存/管道中短暂存在。

### 3.3 响应

成功（一行）：

```json
{"type":"result","status":"ok","request_id":"warm-0","generation":1,"expires_at_ms":1798631271077,
 "completed_at_ms":1798631271800,"width":640,"height":480,
 "objects":[{"label":"clock","label_id":85,"confidence":0.5463,"bbox":[88.87,125.36,247.09,286.96]},
            {"label":"cell phone","label_id":77,"confidence":0.356,"bbox":[272.88,120.02,383.29,346.92]}],
 "latency_ms":47.0,"memory":{"budget_mib":512,"peak_allocated_mib":32.09,"allocated_mib":16.87,"reserved_mib":80.0,"free_mib":7008.0}}
```

- 顶层 `request_id/generation/expires_at_ms` 必须原样回显；`completed_at_ms` 在推断和 endpoint 后墙钟取值，成功时必须 `completed_at_ms < expires_at_ms`。
- `objects`：按 `confidence` **非递增**（并列/同分允许；同分按原始候选索引稳定打破，**不是**要求严格降序），最多 `max_objects` 条；低阈值被过滤；`confidence >= min_confidence` 才保留（阈值是闭区间，0.0 也合法）。`confidence` 有限且 [0,1]，输出四舍五入 4 位小数；`bbox` 是 **`xyxy = [x1,y1,x2,y2]`**，原点在左上，单位是请求原图像素（不是 320×320 内部坐标），满足 `0 <= x1 < x2 <= width` 且 `0 <= y1 < y2 <= height`，四舍五入 2 位小数；允许 ±0.001 px 的浮点过冲夹到边界，真正越界/反序/零面积/四舍五入后坍缩一律拒绝。`label_id` 是上面 91 槽原始槽号；`label` 是该槽名。对象只含这四个键。
- **过滤与拒绝的区别**：原始模型 300 条候选中，槽 0（`__background__`）与 10 个 `N/A` 占位槽直接丢弃（不输出、不报错）；有效类但低分被阈值丢弃；最终最多 `max_objects` 条。任何非占位候选若 `label_id` 越界/非整数、`confidence` NaN/Inf/越界、`bbox` 非有限/反序/零面积/越界，整个请求 typed refused `invalid_engine_output`（无 `objects`）。未知标签名不会从 worker 发出；第二阶段 Rust 桥 [local_detector.rs](../kernel/src/local_detector.rs) 已对 `__background__`/`N/A`/大小写绕路、label↔label_id 不一致等 poison 再校验（§9）。
- 成功结果还有数值 `latency_ms` 与 `memory`（budget/peak_allocated/allocated/reserved/free，单位 MiB，会先对 allocator 做预算检查）。它们只是 worker 诊断；未来 `detector.result` 信号应只取结构化对象、尺寸、generation/expiry。无像素、无 base64、无路径、无请求原文。
- 实际默认阈值 0.30 下 SSDLite 的 300 条原始候选只余少量对象（本机合成图为 2 条）；全部 JSON `allow_nan=False` 写出。

过期（`expired`；没有 `objects`、没有 `completed_at_ms`）：

```json
{"type":"result","status":"expired","request_id":"exp-2","generation":1,"expires_at_ms":1000,"reason":"expired_after_inference","observed_at_ms":1000}
```

`reason` 是 `expired_before_inference` 或 `expired_after_inference`；`observed_at_ms` 是该次墙钟观察值（半开判定时 `observed_at_ms >= expires_at_ms`）；echo 不变。

拒绝（`refused`；没有 `objects`）：

```json
{"type":"result","status":"refused","request_id":"ref-1","generation":3,"expires_at_ms":1100,"code":"invalid_engine_output","message":"raw detection ...","cpu_fallback":false,"retry_local":false}
```

请求有合法 header 后，`invalid_request`（image 字段/值不合法）、`frame_too_large`、`invalid_engine_output`、`cuda_oom`、`vram_budget_exceeded`、`worker_internal` 都回显原 `request_id/generation/expires_at_ms`，且无 `objects`。`invalid_engine_output` 是当前进程可继续服务的 typed 拒绝；`cuda_oom`/`vram_budget_exceeded` 发出后分别以 6/5 退出；`worker_internal` 发出后以 7 退出，避免状态不明继续服务。没有 CPU 重试。

无法建立合法 envelope 的输入（非法 JSON、非对象、未知 `type`、非法 header 字段如坏 `request_id`/`generation`/`expires_at_ms`、缺失/多余顶层字段）回顶层 `error`，不猜测/不信任回显：

```json
{"type":"error","protocol":1,"code":"invalid_request","message":"request_id must be 1..64 characters from [A-Za-z0-9_.:-]"}
```

顶层错误 code 为 `invalid_json`、`invalid_request`、`line_too_large`。无 `request_id`/`objects`/`completed_at_ms`，进程继续读下一行。`shutdown` 优雅退出 0，后续行不再处理；EOF 也退出 0。同一进程可顺序服务任意多个 `detect`（单在途；协议本身不提供并发/取消；取消、deadline、kill、reap 由第二阶段 Rust 桥在父进程实现，见 §9）。意外异常在服务和启动边界被捕获并转成 typed JSON，不打印 traceback；stdout 坏/断开时仅静默非零退出。

## 4. 确定性测试替身（fake）与默认测试

`python tools/local_detector/fake_detector_worker.py --weights <ignored> --vram-budget-mib 512 --min-confidence 0.30 --max-objects 32 --max-frame-bytes 25165824`

fake 只导入 stdlib 与共享 `detector_protocol`；不导入 torch/Pillow，不读 `--weights`（接受但忽略，便于与真 worker 同启动参数），不碰 GPU/文件/网络。它的 ready 是合法 schema 的固定 fixture（`engine_version:"fixture-fake"` 等）；`objects` 是固定候选，不是模型输出，不得用于任何精度/延迟/显存结论。默认阈值 0.30 下假对象为 `cell phone 0.91, laptop 0.74, person 0.61, cup 0.42, book 0.33`（`toothbrush 0.17` 被过滤），并随 `--min-confidence`/`--max-objects` 过滤/截断；空结果仍是 `status:ok, objects:[]`。

测试钩子（默认关闭；详细列表见 fake 文件头）：

- `--mode ok|refuse|hang|no-read`、`--delay-ms`、`--refuse-code`、`--expire-after-inference`（确定性返回 after-inference expired，`observed_at_ms=max(now,expires)`，无 objects）、`--startup-refuse-code/--startup-exit-code`。
- `--anomaly KIND` + `--anomaly-after N`：篡改结果，供 Rust 响应校验用。含 `invalid_json`、`unknown_status`、`wrong_request_id/generation/expires`、`wrong_dimensions`、`missing_objects/width/echo`、`wrong_type`、`extra_top_level`、`bad_confidence/negative_confidence/nan_confidence/inf_confidence`、`bbox_reversed/out_of_bounds/zero_area/wrong_length`、`unknown_label/placeholder_label/label_id_mismatch/case_label/object_extra_field`、`too_many_objects`、`crash`，以及第二阶段为 Rust 桥新增的 `confidence_tie`（前两条并列，必须接受）、`confidence_increasing`（前两条交换成递增，必须 poison）、`completed_after_expiry`（ok 但 `completed_at_ms == expires_at_ms`，必须 poison）、`expired_with_objects`（expired 却带 objects，必须 poison）。
- `--bad-ready KIND`：篡改 ready（protocol、engine、engine_version、torch、cuda、device、device_name、budget、network、missing-vram、wrong-sha、weights-bytes、classes-count、max-objects、min-confidence、max-frame-bytes、missing-field、cpu-fallback；复核后新增 `bare-cuda` 把 device 设为裸 `cuda`，必须被拒）。
- `--start-marker PATH`（在延迟/挂起前原子写 pid/request/generation/expiry）、`--lifecycle-log PATH`（append-only ready/detect 事件）、`--dump-env PATH`（写环境变量名排序列表）、`--oversize-bytes N`（写一个未终止超长行后 sleep）。
- 第二阶段新增（全部默认关闭、不改变默认行为）：`--ready-delay-ms N`（发出 ready 前 sleep；测启动 timeout/cancel）、`--hold-result-ms N`（算出合法 ok 结果后先 sleep 再发出且不重新检查 expiry；确定性制造 delivery-time expiry）、`--stderr-bytes N`（ready 前向 stderr 写一行 N 字节填充加尾标记；测排空与有界 tail）、`--shutdown-marker PATH`（读到 `shutdown` 时原子写 `{event:"shutdown",pid}`；测 Drop 发 shutdown）。复核修复又加：`--ready-at-unix-ms EPOCH_MS`（等到共享墙钟才发 ready；测 startup deadline 边界）、`--result-busy-ms FLOAT`（收到请求后忙等到 FLOAT ms 再完成正常 ok；测 request deadline 边界）、`--flood-lines N`/`--flood-line-pad-bytes N`/`--flood-delay-ms N`（首个 ok 后向 stdout 写 N 条空格填充的合法 JSON expired 结果长行，并追加 lifecycle `flood` 事件；测有界事件队列与洪泛回收）、anomaly `top_level_error_big_code`（顶层 error 带 200,000 字节 code 与 1,000 字节 message；测 message/code 截断）与 bad-ready `bare-cuda`。`--dump-env`、`--mode no-read`、`--oversize-bytes` 及这些新钩子已由 §9 的 Rust 桥测试真实子进程覆盖；Python 默认 71 测仍不单独调用它们。

### 4.1 确定性命令与实测结果

在干净 worktree 根目录：

```powershell
python -m unittest discover -s tools/local_detector -p "test_*.py" -v
```

实测（第二阶段给 fake 加默认关闭钩子后重跑）：**`Ran 71 tests in 7.275s` / `OK (skipped=6)`，exit 0**；第一阶段原测为 `Ran 71 tests in 8.043s`，仍是同 71 个测试。执行通过 65 个 = 纯 stdlib 64 个（core 42 + fake 22）+ Pillow 场景重建 1 个；跳过 6 个真实 GPU 测试（显式 skip 原因给出所需环境变量）。不需要权重、GPU、torch 或网络即可跑绿；Pillow 是该场景重建测试的可选依赖，没有 Pillow 时该 1 项也 skip 并标明。

覆盖清单：

- `test_detector_core.py`：91 槽/80 有效类/10 N/A；严格 JSON 重复键与 NaN/Infinity；header 与 image 字段/类型/范围/长度/base64；行预算、CRLF、无换行 EOF、超长行后继续；归一化排序/阈值闭区间/背景与 N/A 过滤/未知 label_id 拒绝/NaN/Inf/负或 >1 置信度/反序/零面积/越界/四舍五入坍缩/最大条数上限/同分稳定；mock 时钟下过期前、解码期间过期、推断后过期丢弃 objects、恰好到期半开、合法 image 拒绝、inference 拒绝 typed、JSON 不允许 NaN；path/token 清洗；manifest 与代码常量一致；交付树无权重/图片/raw 证据。
- `test_fake_detector_worker.py`（22 个真 subprocess 黑盒）：ready 字段；同进程按序多请求、echo、lifecycle 一次 ready/同 PID、优雅 shutdown/EOF；阈值/上限/空结果；恶意 JSON/非 UTF-8/重复键/非法 header/非法 image/超长 20 KB 行后仍能服务；过期前（不推理/lifecycle 无 detect）与过期后钩子无 objects；refusal 模式；startup refusal typed 非零；全部 echo 与对象 poison 钩子可观察；`--anomaly-after`；`bad-ready`；hang 模式 start marker 后仍存活再 terminate；成功/错误/日志/标记文件均不含 raw 像素或 base64 帧。
- `ProceduralFixtureTests`：Pillow 12.2.0 下渲染 640×480 场景，RGBA8 SHA-256 `ea7c0d15…1744`、PNG SHA-256 `eac22b6f…0d96` 与可行性缓存场景逐字节一致（仅为重建验证；原图不提交）；其它 Pillow 版本只断言尺寸/确定性/alpha，避免 PNG 编码器差异误报。

## 5. 真实 GPU 可选测试、自测与实测证据

### 5.1 环境与 opt-in

本机实测：Windows 11 10.0.26200 x86_64；Python 3.14.4；torch `2.14.0.dev20260613+cu126`；torchvision runtime `0.29.0.dev20260613+cu126` / dist `0.27.0+cu126`；CUDA runtime 12.6；`NVIDIA GeForce RTX 4060 Laptop GPU` 总显存 8187.5 MiB；证据采集时 `free_mib_before_load=7106.0`；Pillow 12.2.0。权重只在外部缓存，测试绝不下载/写入它。

```powershell
$env:HR_LOCAL_DETECTOR_RUN_GPU_TESTS = "1"
$env:HR_LOCAL_DETECTOR_WEIGHTS = "<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth"
# 可选：$env:HR_LOCAL_DETECTOR_EVIDENCE_OUT = "<external-scratch>/gpu-test-summary.json"
python -m unittest discover -s tools/local_detector -p "test_*.py" -v
```

未设 `HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1` 或权重路径不存在时 6 个 GPU 测试显式 skip（不是假绿）；缺 Pillow 时场景测试也 skip。

本次实操结果（同机一次）：**`Ran 71 tests in 56.753s` / `OK`，exit 0**，6 个可选真实 GPU 测试全过：
1. `test_protocol_smoke_ready_expired_and_six_sequential_requests_on_one_process`：真实子进程 ready；先发过期请求得到 `expired_before_inference` 无 objects、进程仍存活；随后同一 child 连续 6 个请求顺序 ok、echo/completed/尺寸/schema/阈值/上限/bbox 全校验；至少一个对象且命中 `cell phone`；显式不把其它类别当准确。
2. `test_offline_load_succeeds_with_downloaders_and_weights_loader_blocked`：子进程阻断 `torch.hub.*`/`urllib.request.urlopen`/`WeightsEnum.get_state_dict` 后仍成功严格装载并 ready，桩调用列表为空。
3. `test_cuda_hidden_refuses_cuda_unavailable_exit2_no_cpu_fallback`：环境 `CUDA_VISIBLE_DEVICES=-1` → typed `cuda_unavailable`，exit 2。
4. `test_budget_above_free_vram_refuses_vram_insufficient_exit3`：`--vram-budget-mib 100000` → `vram_insufficient`，exit 3。
5. `test_tiny_allocator_budgets_refuse_typed_nonzero_without_cpu_fallback`：4/8/16 MiB → `cuda_oom`，exit 6，均在 `to_device`；无 CPU 回退/重试标志。
6. `test_missing_truncated_and_tampered_weights_refuse_typed_exit4_before_torch`：不存在路径 → `model_missing` exit 4；截断 1024 B → `model_checksum_mismatch` exit 4（`actual_sha256:null`）；复制权重后翻转最后 1 字节（同大小）→ `model_checksum_mismatch` exit 4（实际 SHA 不同）；原始外部缓存权重未被修改（测试结束时再核 SHA）。

### 5.2 `--self-test --runs 6`（进程内协议处理路径）

```powershell
python tools/local_detector/detector_worker.py --weights "<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth" --vram-budget-mib 512 --self-test --runs 6 --out "<external-scratch>/gpu-selftest.json"
```

脱敏证据 [gpu-selftest-2026-12-30.json](../tools/local_detector/evidence/gpu-selftest-2026-12-30.json)（9,069 B，SHA-256 `e547e1d60e82cb76c8f29d6351c158be587551cccf1b4129456b50d5882cd2ab`；generated `2026-12-30T11:58:18Z`），exit 0；测量命令外层墙钟 12,550 ms（含新 Python 进程/torch 导入/装载/warmup/6 次/写出；单次观察，不是 SLA 或冷启动保证）。要点：

- ready：`load_ms` 517.62、`warmup.ms` 1439.358；`vram` allocated 13.34 / reserved 80.0 / peak_allocated 42.76 MiB，before-load free 7106.0、total 8187.5 MiB；budget 512。
- 6/6 `status ok`，`all_echo_ok=true`，`object_counts=[2,2,2,2,2,2]`，labels `["clock","cell phone"]`；每轮最高分是篮球被判为 `clock 0.5463`（bbox `[88.87,125.36,247.09,286.96]`），手机判为 `cell phone 0.356`（bbox `[272.88,120.02,383.29,346.92]`，`cell_phone_detected_runs=6`）；未把 `clock` 或其它误分类当精度。
- 全 6 轮 `wall_ms`（协议处理 + 计时，不含 JSON/管道）`[73.431,61.942,58.247,55.870,55.423,54.509]`；`latency_ms` `[65.440,52.770,47.940,48.276,46.891,45.883]`；去掉首轮的 warm `wall_ms` p50 `55.870`，`latency_ms` p50 `47.940`（min 45.883 / max 52.770）。单请求 memory peak 32.09、reserved 80.0 MiB（allocated 16.87、free 7008.0）。这些是 SSDLite 单次短测，不是吞吐/尾延迟基准；首次开发运行曾见 ~47.7 s 外层墙钟，冷启动导入波动大。

### 5.3 真实子进程 JSONL 协议证据（含拒绝探针）

```powershell
python tools/local_detector/collect_gpu_evidence.py --weights "<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth" --vram-budget-mib 512 --runs 6 --out "<external-scratch>/gpu-protocol-smoke.json"
```

脱敏证据 [gpu-protocol-smoke-2026-12-30.json](../tools/local_detector/evidence/gpu-protocol-smoke-2026-12-30.json)（15,938 B，SHA-256 `3eb6c9bce9e684ea25b795c2a8680e58289afaeab9d38b0b9e63a7cac544c6a8`；generated `2026-12-30T11:58:55Z`），exit 0；本次收集器外层墙钟 34.9 s（含 8 个拒绝探针的独立子进程）。它真正通过 stdin/stdout 管道 JSONL 调用真 worker：

- ready + 过期 + 6 请求 + shutdown 全在**同一个 child 子进程**内顺序完成；collector 观测 `spawn_wall_ms=5966.16`（即 Popen→ready 约 6.0 s 的单次观察；早期文稿曾写 5.1 s，已按 collector 证据更正），ready `load_ms=248.09`、`warmup.ms=469.548`、budget 512、allocated 13.34 / reserved 80.0 / peak 42.76 MiB、free before 7106.0 / after 7008.0 / total 8187.5。
- 先发 `gpu-evidence-expired`（`expires=now-1000`）：`status:"expired"`、`reason:"expired_before_inference"`、echo 全等、无 `objects`/`completed_at_ms`，child 仍存活；随后 6 次 `gpu-evidence-0..5` 全 `ok`、echo 全匹配、`object_counts=[2,2,2,2,2,2]`、labels `["clock","cell phone"]`，`shutdown` exit 0。
- 每请求外层 `wall_ms`（base64+JSON 编码、管道、worker、父端解码）`[71.060,76.860,91.900,85.000,80.560,105.070]`（p50 80.56 / max 105.07）；worker 自报 `latency_ms` `[50.804,50.762,66.559,57.517,55.179,79.901]`（p50 55.179 / max 79.901）。每轮 memory peak_allocated 32.09、reserved 80.0 MiB（budget 512）。注意 collector 的 `wall_ms` 包括父端发送整帧 base64（1.23 MB RGBA → ~1.64 MB base64）和 JSON，故高于 self-test 的进程内 `wall_ms`。
- 合成图对象每轮相同：`clock 0.5463` bbox `[88.87,125.36,247.09,286.96]`（篮球被误当钟）；`cell phone 0.356` bbox `[272.88,120.02,383.29,346.92]`（记录到与程序化手机图标参考矩形 `[278,118,383,339]` 的 IoU 均为 0.9101）。**这仅说明管线/框映射在该合成图上工作，且该图已暴露误分类；不是真实 UI 精度，不能把框直接当点击目标。** 默认 0.30 下 300 条原始候选过滤后剩 2 条；没有把低分/占位/多余对象发出。
- 8 个拒绝探针（每个独立 child，仅发 `startup_error` 一行后退出；没有任何 `ready`）：

| 探针 | code / exit | measured wall_ms |
| --- | --- | ---: |
| `CUDA_VISIBLE_DEVICES=-1`（权重有效、budget 512） | `cuda_unavailable` / 2 | 2110.83 |
| `--vram-budget-mib 100000` | `vram_insufficient` / 3 | 2524.93 |
| `--vram-budget-mib 4` | `cuda_oom`（phase `to_device`）/ 6 | 6183.48 |
| `--vram-budget-mib 8` | `cuda_oom`（phase `to_device`）/ 6 | 3589.23 |
| `--vram-budget-mib 16` | `cuda_oom`（phase `to_device`）/ 6 | 9178.78 |
| 不存在的权重路径（临时目录） | `model_missing` / 4 | 114.35 |
| 截断为 1024 B 的临时副本 | `model_checksum_mismatch` / 4（`actual_bytes:1024, actual_sha256:null`） | 103.71 |
| 同大小翻转末字节的临时副本 | `model_checksum_mismatch` / 4（实际 SHA 不同） | 172.64 |

（wall_ms 是单次本机观察，受进程启动/环境负载影响；不是时延保证。拒绝总是 typed、`cpu_fallback:false`、`retry_local:false`、非零退出。）**预算语义**：`set_per_process_memory_fraction` 与 allocator 统计只约束本进程 torch；不是 OS 级 GPU 分区，不预留其它进程的显存；free 预检是近似；CUDA context 等整卡开销看 `device_free`/`free_mib`。默认 512 MiB 对实测 peak 32–43 MiB / reserved 80 MiB 有充足余量；未系统标定最小可行预算。也未测 OCR/ASR 共驻或长稳/热节流。

### 5.4 证据脱敏与审计

- 两个证据文件仅含 worker ready 元数据、结构化 labels/bboxes/confidence/尺寸/epoch 时间、墙钟/延迟/显存数字、fixture 描述与哈希、typed error 行、隐私说明；**无 raw 像素、无 base64 帧、无权重字节、无 `--weights` 路径/临时目录/用户名/工作区绝对路径**。已扫描 drive path（`D:/…`）、`HyperReactor-Workspace`/`local-vision-cache`、用户名、`"data":`/`"image":` 键与长 base64 token；证据只在说明文字里出现 `base64`/`rgba8` 字面词。测试 `test_deliverables_contain_no_weights_images_or_raw_evidence` 持续审计该边界：`tools/local_detector` 下不允许 `.pth/.pt/.bin/.onnx/.png/.jpg/.jpeg/.gif/.bmp/.webp/.rgba8`，证据不得含本地路径/长 token。
- 原始场景 PNG/RGBA 只在开发期写入 `.hrl-scratch` 临时目录用于哈希核对，未复制进仓库；权重始终只在外部 cache。**没有提交、修改或上传任何权重的副本。**

## 6. 隐私、可信边界与不能声称的东西

- 原始 RGBA 只在调用进程内存与本地 stdin 管道中；真实 worker 不写文件、不打开 socket、不调用下载器、不输出像素/base64/请求原文/路径/traceback。错误文本经边界/路径清洗。fake 的无 raw 测试覆盖 stdout、stderr、start marker、lifecycle log；真 GPU 证据也做了上述脱敏扫描。
- **模型不是沙箱**：worker 与用户同权限；同用户可读文件、已安装 site-packages 和传入的 `--weights` 都是可信配置。只运行审阅过的 worker，不能当作运行不可信代码的隔离层。第一阶段 harness 继承环境；**第二阶段 Rust 桥**在 `Command::env_clear()` 后只回填最小 runtime/CUDA/torch 白名单并固定 `PYTHONIOENCODING=utf-8`/`PYTHONUTF8=1`（见 §9.2），并以总 deadline、取消轮询、kill/reap 收窄传输边界；这只减少意外继承，不是 OS 沙箱或文件/网络隔离。
- worker 的 `generation`/`expires_at_ms` 只是回显 token 与本地过期门；**不是授权或新鲜度权威**。第三阶段（§10）的测试内 in-process Program 示例证明 Host 会在 commit 时独立检查帧证据 age、scene generation、live permission 与取消（`ctx.signal`/`ctx.cancellation`）；**生产 Host 仍未注册该 operator/默认启用**，也未做跨进程/跨 round 绑定或消费者侧单调 generation/expiry 护栏（测试 listener 只是接收者，不做独立过期判断）。
- 不自动云端回退；没有云请求/付费 API。worker 本地失败只返回 typed 拒绝，不发送图像或框给任何远端。第三阶段测试演示 `detector.failed` 只唤醒显式配置的 LLM fallback Trigger（ScriptedTransport 记录 1 次请求；无 fallback 时 0 次），仍无生产云端回退代码或真实网络调用。
- **非 UI 精度**：COCO 80 类对网页控件、小图标、中文、图表、遮挡/暗色 UI 的召回未知；本合成卡通图已把篮球误分成 `clock`、没有可靠识别苹果；`cell phone` 只是在该程序化图上的管线 smoke。不能以“没检出”证明不存在对象，也不能把 bbox 当屏幕坐标/DPI 映射或据此执行破坏性/高权限动作；第一版只是本地观察，不是 OCR 替代品或通用 UI 理解。

## 7. 已知限制与未测边界

- **未接生产（第三阶段后仍如此）**：已有独立 Rust 薄桥 [local_detector.rs](../kernel/src/local_detector.rs) 与确定性/可选 GPU 测试（§9），以及测试 target 内的真实 Host + Trigger + in-process Program 示例（§10）证明 `change_frame`→`DetectorWorker`→`ctx.signal` 调用链、权限/帧证据 age/scene generation/取消/结构化失败在真实 Host 下可运行。**仓库仍没有生产 operator 注册、默认启用、内置 Trigger/CLI 配置或生产 Host 接线**；§10 的 Program 只在 `kernel/tests/local_detector_operator.rs`；未改 OCR、ROADMAP 或生产默认。下一步是把该测试示例提升为经审阅的生产 operator 注册/默认策略，并补真实 GPU 负路径与消费者侧 generation/expiry 护栏；本阶段不替使用者默认开启。
- **取消/超时/重启边界**：worker 自身仍只按 stdin 顺序服务，无内部请求超时/取消令牌；第二阶段桥在父进程实现 startup/request deadline、取消轮询、阻塞写/挂起读的 kill+reap，并在任何 Err 后 poison（无自动重试/重启）。没有 worker 池/空闲 TTL/并发/批处理/预热复用。冷启动参考：第一阶段 collector 一次 `spawn_wall_ms=5966.16`（约 6.0 s）；第二阶段 debug 桥 GPU smoke 多次单机观察：`spawn_wall_ms` 12674.843（12.7 s）、5654.689（5.65 s）、修复后重跑 10635.401（10.64 s），均含 Python/torch 导入、装载与 warmup；开发期首次冷跑曾到 ~47 s；热请求仅几十 ms。默认 `startup_ms=60_000` 覆盖本次 12.7 s，但不是 SLA；冷启动更慢时应显式调大 `startup_ms`。
- **真实 GPU 覆盖范围**：仅一台 RTX 4060 Laptop 8GB、Windows 11、上述精确 torch/torchvision 构建、一个 worker、一个顺序调用者；第一阶段只跑了 6 次短序列 + 自测；第二阶段桥 smoke 只跑 1 spawn + 2 detect（§9.7）；第三阶段 operator 真 GPU 仅再跑 1 次 Host→operator→listener 成功路径（§10.7）；未证明长稳/显存不漂移/热节流/多 worker/并发/其它 GPU，也未测 OCR/ASR 共驻。
- **真实 GPU 未直接触发**：`expired_after_inference`（只通过 mock 时钟单元测试丢弃 objects 与 fake `--expire-after-inference` 钩子验证；真实计时不稳定，不硬造）；`invalid_engine_output` 的实际 GPU 触发（纯归一化单测覆盖所有 poison；fake 钩子覆盖响应侧）；`vram_budget_exceeded` post-check exit 5 的真实触发（4/8/16 MiB 实测走 `cuda_oom` exit 6；未对 budget 边界系统扫描）；state_dict 校验通过后文件内容损坏（SHA 不符会先被拒绝，未构造同 SHA 的坏 state_dict）；推理中 OOM（collector 只有启动/搬设备 OOM）；非默认 `--min-confidence`/`--max-objects` 的真 GPU 组合（mock/fake 与归一化单测覆盖）；取消/超时（第一阶段未实现；第二阶段用 fake 钩子/桥单测覆盖，真实 GPU smoke 只走成功两连请求，见 §9.7）。第三阶段 operator 的 GPU 也只跑成功路径；GPU 上的 TTL expiry/refusal/startup refusal/cancel/timeout/flood 均未重跑，由 fake/Host 确定性测试（§10）与既有 bridge fake 测试覆盖，不能外推为真实 GPU 负路径证据。
- **只支持范围**：仅 SSDLite320 MobileNetV3-Large COCO_V1；不选 FasterRCNN/ONNX/OpenCV DNN/其它模型；只接受 `rgba8` 紧致帧（alpha 丢弃），不接受 RGB/编码图/截图文件；默认 `max_frame_bytes` 24 MiB 意味着即使尺寸 ≤4096，超大帧（如 4096×4096 RGBA=64 MiB）需显式调大上限到 ≤67,108,864，且大帧未做真 GPU 性能测试。
- **平台/依赖**：只在 Windows x86_64 实测；Linux/macOS 未测。场景重建的精确哈希只在 Pillow 12.2.0 固定；其它 Pillow 版本测试只验证确定性与尺寸。fake 是纯 stdlib，但真实 worker 依赖环境里的 Python 3.14.4 + torch/torchvision/Pillow/NVIDIA CUDA；没有新增硬依赖。
- **fake 钩子覆盖**：第一阶段默认套件不单独调用 `--dump-env`/`--mode no-read`/`--oversize-bytes` 及第二阶段新增钩子；§9 的 Rust 桥测试已真实子进程覆盖 `--dump-env`（env canary target）、`--mode no-read`（stalled write timeout/cancel 与 Drop 有界）、`--oversize-bytes`（stdout 超长）、`--ready-delay-ms`、`--hold-result-ms`、`--stderr-bytes`、`--shutdown-marker`、`--ready-at-unix-ms`、`--result-busy-ms`、`--flood-lines`/`--flood-line-pad-bytes`/`--flood-delay-ms` 及新增 anomaly/bad-ready。fake 默认行为未变（Python 71 测重跑 OK）。
- **离线不是 OS 隔离**：权重路径/哈希检查与阻断 loader 的测试证明实现未触网；未做防火墙/断网系统级证明；torch/torchvision 其它间接网络行为未审计。
- **时钟**：本地 TTL expiry 用墙钟 epoch ms，系统时钟回跳会延长窗口；第三阶段测试证明 Host 的证据 deadline 与 scene generation 才是 commit 权威（§10），两套时钟独立：Host ManualClock 控制 age/generation，wall-clock 控制 worker/bridge TTL。生产接线仍待未来。

## 8. 复现命令汇总与下一步

```powershell
# 0) 操作员在外部 cache 放置固定权重（worker 不下载）；核对示例：
Get-FileHash -Algorithm SHA256 "<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth"
# 期望 a79551df90c79834bcd3bb3845ef9d966b5449a3a9b2833ae8404778ca5d65d2；字节 14069355

# 1) 默认确定性套件（无需权重/GPU/torch）
python -m unittest discover -s tools/local_detector -p "test_*.py" -v

# 2) 可选真实 GPU 套件
$env:HR_LOCAL_DETECTOR_RUN_GPU_TESTS = "1"
$env:HR_LOCAL_DETECTOR_WEIGHTS = "<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth"
python -m unittest discover -s tools/local_detector -p "test_*.py" -v

# 3) 可选真 GPU 自测（脱敏 JSON；--out 放外部 scratch）
python tools/local_detector/detector_worker.py --weights "<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth" --vram-budget-mib 512 --self-test --runs 6 --out "<external-scratch>/gpu-selftest.json"

# 4) 可选协议 smoke + 拒绝探针（脱敏 JSON；输出放外部 scratch，再人工审核后复制）
python tools/local_detector/collect_gpu_evidence.py --weights "<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth" --vram-budget-mib 512 --runs 6 --out "<external-scratch>/gpu-protocol-smoke.json"

# 5) 可选只看/另存程序化 fixture（只写外部目录；不要提交 PNG/RGBA）
python tools/local_detector/make_fixture.py --out "<external-scratch>/detector-fixture"

# 6) 第二阶段 Rust 桥确定性测试（无需 GPU/权重/网络；真实 Python fake 子进程）
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_detector_bridge
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_detector_env
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --lib local_detector

# 7) 第二阶段可选真实 GPU 桥 smoke（默认 #[ignore]；先设上面 HR_LOCAL_DETECTOR_WEIGHTS；输出放外部 scratch）
$env:HR_LOCAL_DETECTOR_RUN_GPU_TESTS = "1"
$env:HR_LOCAL_DETECTOR_WEIGHTS = "<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth"
$env:HR_LOCAL_DETECTOR_BRIDGE_EVIDENCE_OUT = "<external-scratch>/detector-rust-bridge-gpu.json"
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_detector_gpu -- --ignored --test-threads=1 --nocapture

# 8) 第三阶段真实 Host/Trigger 测试内 operator 示例：确定性套件（真实 Python fake；无 GPU/权重/网络）
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_detector_operator -- --test-threads=1 --nocapture

# 9) 第三阶段可选真 GPU operator happy path（默认 #[ignore]；先设上面 HR_LOCAL_DETECTOR_WEIGHTS 与 HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1）
$env:HR_LOCAL_DETECTOR_RUN_GPU_TESTS = "1"
$env:HR_LOCAL_DETECTOR_WEIGHTS = "<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth"
cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_detector_operator -- --ignored --test-threads=1 --nocapture
```

本次实测：第一阶段默认 `Ran 71 tests in 8.043s, OK (skipped=6)`（第二阶段加 fake 钩子后重跑 `Ran 71 tests in 7.275s / 8.764s, OK (skipped=6)`，仍是同 71 测）；第一阶段 opt-in GPU `Ran 71 tests in 56.753s, OK`；自测 6/6、协议 6/6、8 拒绝探针全 typed。第二阶段修复后默认 `local_detector_bridge` **27 passed**（3.43s）；`local_detector_env` **1 passed**（0.13s）；`--lib local_detector` **7 passed**（0.00s，383 filtered out）；可选 `local_detector_gpu` **1 passed**（修复后 12.03s；历史 14.00s/6.87s，详见 §9.7）。第三阶段 `local_detector_operator` 默认 **11 passed; 0 failed; 1 ignored**（多次重跑 5.47–7.98s，最终验证 7.84s；取消测试 revoke RUN→worker 退出耗时 3.80–29.24 ms，最终验证 11.17 ms）；可选 `--ignored` 真 GPU **1 passed; 0 failed; 11 filtered out**（多次运行 14.23s / 12.99s / 7.07s，最近 rustfmt 后 7.07s；对象/延迟 summary 见 §10.7）。以上均为本机实测记录（多次运行波动见上），不是 SLA/吞吐/精度/共驻证明。

**下一步（第三阶段后）**：第三阶段只在 `kernel/tests/local_detector_operator.rs` 内用真实 Host + Trigger + in-process Program 示例验证了 `change_frame`→`DetectorWorker`→`ctx.signal` 调用链与 commit 时的 live permission、帧证据 age、scene generation、上层取消（revoke RUN→`ctx.cancellation`）和脱敏失败信号（§10）。**仍未做**：生产 operator 注册/默认启用/内置 Trigger 或 CLI 开关、生产 Host 接线、消费者自身 generation/expiry 护栏、真实 GPU 上的 expiry/refusal/cancel/timeout/flood 负路径、本地结果到点击/坐标映射、跨进程/跨 round 绑定。回滚：第三阶段只加一个测试 target 和本文档 §10，可单独 revert 该 commit 而不影响前两阶段或其它 worktree；前两阶段也保持可单独 revert。

## 9. 第二阶段：独立 Rust 薄桥（kernel/src/local_detector.rs）

**Status: additive independent module. 不接 Host / Trigger / ProgramCtx，不写信号、不改生产默认、不改 OCR；仅在 kernel/src/lib.rs 增加一行 pub mod local_detector;，并给 fake 加默认关闭的测试钩子。** 模块只依赖 std + serde/serde_json（base64 编码器在模块内自实现，不启用额外 feature）。未复制 OCR 的 1,000+ 行桥接代码；只沿用本地 Python JSONL worker 的传输/生命周期模式并按探测器协议收紧。

### 9.1 公开 API 与默认值

~~~rust
pub fn wall_clock_ms() -> u64;                      // epoch ms，半开 expiry: now >= expires 即过期

pub struct DetectorConfig {
    pub python: OsString,            // 默认 env HR_LOCAL_DETECTOR_PYTHON，否则 "python"
    pub worker_script: PathBuf,      // DetectorConfig::new(worker_script, weights) 显式必填
    pub weights: PathBuf,            // 显式必填；桥不读取/不下载/不猜测权重
    pub device_index: u32,           // 默认 0，传给 --device-index 并核对 ready 的 cuda:n
    pub vram_budget_mib: u64,        // 默认 512
    pub min_confidence: f64,         // 默认 0.30
    pub max_objects: usize,          // 默认 32（合法 1..=256）
    pub max_frame_bytes: usize,      // 默认 24 MiB（合法 1..=67,108,864）
    pub max_response_bytes: usize,   // 默认 1 MiB（响应行上限）
    pub startup_ms: u64,             // 默认 60_000
    pub request_ms: u64,             // 默认 30_000
    pub extra_args: Vec<String>,     // 追加在标准参数后；测试替身用，真 worker 拒绝未知 flag
}
// builders: with_device_index / with_vram_budget_mib / with_min_confidence /
// with_max_objects / with_max_frame_bytes / with_max_response_bytes /
// with_timeouts_ms(startup_ms, request_ms) / with_extra_args / python_program

pub struct DetectorFrame<'a> { pub width: u32, pub height: u32, pub rgba: &'a [u8] }
pub struct DetectorRequest<'a> {
    pub request_id: &'a str, pub generation: u64, pub expires_at_ms: u64,
    pub frame: DetectorFrame<'a>,
}
pub struct DetectedObject { pub label: String, pub label_id: u32, pub confidence: f64, pub bbox: [f64; 4] }
pub struct DetectorMemory { pub budget_mib: u64, pub peak_allocated_mib: f64, pub allocated_mib: f64,
                            pub reserved_mib: f64, pub free_mib: f64 }

pub enum DetectorOutcome {
    Detected { request_id: String, generation: u64, expires_at_ms: u64,
               width: u32, height: u32, objects: Vec<DetectedObject>,
               completed_at_ms: u64, latency_ms: f64, memory: DetectorMemory },
    Expired  { request_id: String, generation: u64, expires_at_ms: u64,
               reason: String, observed_at_ms: Option<u64> },
}
impl DetectorOutcome {
    pub fn objects(&self) -> Option<&[DetectedObject]>;
    pub fn signal_payload(&self) -> Option<serde_json::Value>; // 仅 Detected 返回脱敏形状，见 §9.5
}

pub enum DetectorError {
    InvalidRequest(String),                               // 本地请求/配置校验失败，未派发、不 poison
    Cancelled,                                           // 预派发/写/读阶段观察到 cancel；已 kill+poison
    Timeout { phase: &'static str, timeout_ms: u64 },    // phase: "startup" | "request_write" | "detect"
    WorkerExited { code: Option<i32>, stderr_tail: String }, // EOF/崩溃/已 poison
    InvalidWorkerResponse(String),                       // ready/echo/schema/数值/对象/超限 line 校验失败
    StartupRefused { code: String, message: String, details: Value, exit_code: Option<i32> },
    Refused { code: String, message: String },           // status:"refused"；桥仍 kill+poison
    SpawnFailed(String),
}
impl DetectorError {
    pub fn code(&self) -> &str;           // Refused/StartupRefused 返回引擎 code；其余见下
    pub fn message(&self) -> String;
    pub fn details(&self) -> Option<&Value>; // StartupRefused 的 details 对象
    pub fn is_resource_refusal(&self) -> bool; // CUDA/VRAM 策略拒绝，不含自动 CPU 回退
}
~~~

- 构造/启动：
  - DetectorWorker::spawn(config: DetectorConfig, cancel: Option<&dyn Fn() -> bool>) -> Result<DetectorWorker, DetectorError>
  - DetectorWorker::detect(&mut self, request: &DetectorRequest<'_>, cancel: Option<&dyn Fn() -> bool>) -> Result<DetectorOutcome, DetectorError>
  - 诊断/配置：DetectorWorker::ready() -> &Value，DetectorWorker::config() -> &DetectorConfig。
- 错误 code()：Refused/StartupRefused 返回原始引擎 code（如 cuda_oom、vram_insufficient、model_checksum_mismatch、invalid_engine_output）；其它返回 invalid_request / cancelled / worker_timeout / worker_exited / invalid_worker_response / spawn_failed。**message() 返回值始终截到最多 1024 字符**（Unicode 按字符截断，字节数最多约 4 KiB）；StartupRefused/Refused 保存的 message 最多 512 字符；worker 顶层 error 的 code 若为空/超 96 字符/含不安全字符替换为固定 `invalid_worker_error`，error message 截到 200 字符，因此该路径的 message() 也有界（修复 N1）。结构化字段（WorkerExited 的 stderr_tail、StartupRefused 的 details、引擎 code）仍可直接读取。
- 配置在 spawn 前本地校验（任一失败为 InvalidRequest，不启动子进程）：vram_budget_mib>0；min_confidence 有限且 [0,1]；max_objects 1..=256；max_frame_bytes 1..=67,108,864；max_response_bytes>0；startup_ms/request_ms>0；weights 非空。桥不检查 worker_script/weights 的实际存在/权限（由 worker 自己给 typed startup_error；fake 忽略 --weights）。
- 传给 worker 的标准参数：python worker_script --weights weights --vram-budget-mib N --min-confidence X --max-objects N --max-frame-bytes N --device-index N，随后追加 extra_args。--min-confidence 用 Rust f64 的十进制往返表示；ready 回显必须与配置的 f64 完全相等。

### 9.2 环境白名单、启动与 ready 校验

**env 白名单（local_detector.rs 的 ALLOWED_ENV）**：spawn 前先 Command::env_clear()，只从父进程复制下列名字（ASCII 大小写不敏感；另允许 CUDA_PATH_V* 前缀），最后固定设置 PYTHONIOENCODING=utf-8、PYTHONUTF8=1（覆盖任何父值）：

- runtime：SYSTEMROOT、WINDIR、PATH、PATHEXT、TEMP、TMP、USERPROFILE、HOMEDRIVE、HOMEPATH、HOME、APPDATA、LOCALAPPDATA、PROGRAMDATA、COMSPEC、OS、NUMBER_OF_PROCESSORS、PROCESSOR_ARCHITECTURE、LD_LIBRARY_PATH、DYLD_LIBRARY_PATH、LANG、LC_ALL、LC_CTYPE、TZ、XDG_CACHE_HOME。
- GPU/CUDA/torch：CUDA_VISIBLE_DEVICES、CUDA_HOME、CUDA_PATH、CUDA_MODULE_LOADING、CUDA_CACHE_PATH、CUDA_CACHE_DISABLE、CUDA_DEVICE_ORDER、CUDA_LAUNCH_BLOCKING、CUDNN_HOME、CUDNN_PATH、NVIDIA_VISIBLE_DEVICES、NVIDIA_DRIVER_CAPABILITIES、TORCH_HOME、TORCH_EXTENSIONS_DIR、TORCH_CUDA_ARCH_LIST、PYTORCH_CUDA_ALLOC_CONF、PYTORCH_NO_CUDA_MEMORY_CACHING、HF_HUB_OFFLINE、TRANSFORMERS_OFFLINE。
- 绝不继承：PYTHONPATH、PYTHONSTARTUP、PYTHONHOME、PYTHONUSERBASE、CARGO_*、RUSTUP_*、DEEPSEEK_API_KEY、OPENAI_API_KEY、HF_TOKEN、HTTP(S)_PROXY 等任何未列名变量。HR_LOCAL_DETECTOR_PYTHON 只用于父进程定位 python，不会进入 child env。白名单只减少意外继承，不是沙箱（§9.8）。

**启动/ready（startup_ms deadline 从 spawn() 入口即开始计时，覆盖进程创建到通过校验的 ready；cancel 每 ≤20 ms 轮询）**：

- 边界 reader 读一行（受 max_response_bytes 约束）→ 严格 UTF-8 → serde_json → 必须 JSON object；type=="ready" 才继续校验，type=="startup_error" 走 typed 拒绝，其它 type/坏 JSON/非 UTF-8/超长 line 均为 InvalidWorkerResponse。
- ready 必含 24 个字段（type、protocol、engine、engine_version、engine_dist_version、torch、cuda、python、device、device_name、model_filename、model_sha256、weights_bytes、model_license、vram、load_ms、warmup、classes_count、min_confidence、max_objects、max_dim、max_frame_bytes、network、cpu_fallback）。缺失任一 → InvalidWorkerResponse。
- 校验项：
  - protocol == 1；engine == ssdlite320_mobilenet_v3_large_coco_v1。
  - engine_version、engine_dist_version 非空 ≤128 字符；python 非空 ≤64。
  - torch、cuda 必须是非空、以 ASCII 数字开头、≤64 字符且只含 [A-Za-z0-9.+_-] 的数字版本串（真实 2.14.0.dev…+cu126 / 12.6 与 fake "0" 都合法；"not-a-version"、null、空串拒绝）。
  - device 必须显式匹配 cuda:<digits>，且数字必须等于 config.device_index（裸 "cuda"、cudafake:0、cuda:、cuda:abc、cuda:-1、cpu 一律拒绝；修复 N2，不再允许无索引的 cuda）。device_name 非空 ≤256。
  - model_filename 精确等于 pinned 文件名；model_sha256 必须为 64 位小写十六进制且等于固定 a795…65d2（不是仅格式检查）；weights_bytes == 14,069,355；model_license == BSD-3-Clause。
  - classes_count == 80；max_dim == 4096；min_confidence == 配置值（有限）；max_objects == 配置值；max_frame_bytes == 配置值。
  - network == local_weights_only_downloads_disabled；cpu_fallback 必须是布尔 false。
  - load_ms 有限且 >=0。
  - vram.budget_mib == 配置 budget；vram 的 allocated_mib、reserved_mib、peak_allocated_mib、free_mib、total_mib、free_mib_before_load 均须有限且 >=0；peak_allocated_mib 与 reserved_mib 必须 <= budget + 0.05 MiB。
  - warmup.runs 为 >=1 整数，warmup.width == 320，warmup.height == 320，warmup.ms 有限且 >=0。
  - ready 内的未知额外字段被忽略（向前兼容）；失败消息指出字段/原因。
- startup_error：type=="startup_error"、protocol==1、code 为 1..=96 个 [A-Za-z0-9_.:-]、message 为字符串（保留截断至 512 字符）、details 为 object、cpu_fallback 与 retry_local 均为布尔 false；通过后轮询最多 500 ms 取子进程退出码，返回 Err(DetectorError::StartupRefused{code,message,details,exit_code})，spawn 随后的 abort 仍会 kill（若尚未退出）并 reap。格式不合法的 startup_error → InvalidWorkerResponse。
- 启动期间 EOF/崩溃 → WorkerExited{code,stderr_tail}；超时 → Timeout{phase:"startup",timeout_ms:startup_ms}；cancel → Cancelled。**以上所有启动失败路径都 kill+wait（reap）子进程**；spawn 永不返回半活对象。
- 测试覆盖：fake 的 19 种 --bad-ready 全部被拒（protocol/engine/engine_version/torch/cuda/device/device_name/budget/network/missing-vram/wrong-sha/weights-bytes/classes-count/max-objects/min-confidence/max-frame-bytes/missing-field/cpu-fallback/bare-cuda），另验证 device_index 与 cuda:0 不一致被拒；fake startup refusal 的 cuda_unavailable/exit2、vram_insufficient/exit3、model_checksum_mismatch/exit4、custom/exit7 均保留 code/message/details/exit_code；--ready-delay-ms 验证 startup timeout(250ms)、startup cancel、预置 cancel；一个静默 sys.exit(9) 的子脚本验证缺失 ready 为 WorkerExited{code:Some(9)}；--ready-at-unix-ms（墙钟到点才发 ready）验证 deadline 边界晚到 ready 为 Timeout{phase:"startup"}（不因晚醒接受）。

### 9.3 detect：请求校验、过期门、有界传输与 poison

- 单在途：detect 需要 &mut self，同一 DetectorWorker 上严格顺序；成功 Detected 或正常 Expired 保持同一个 child，可继续请求（测试用 lifecycle log 的同一 PID/仅一次 ready 证明连续两请求同 child）。
- 若 alive==false（任何先前的 Err/cancel/timeout/protocol 失败已 poison）：立即 Err(WorkerExited{code:None, stderr_tail:"worker is not running"})，不写 stdin、不重启、不自动重试。
- 本地请求校验（顺序在 cancel/expiry/编码之前；失败为 InvalidRequest，不派发、不 poison，worker 之后仍可用）：request_id 1..=64 ASCII [A-Za-z0-9_.:-]；generation 0..=2^63-1；expires_at_ms 1..=2^63-1；width/height 1..=4096；rgba.len() == width*height*4；解码帧字节数 <= config.max_frame_bytes（64 位 checked 乘法）。测试覆盖空/空格/斜杠/问号/非 ASCII/65 字符 id、generation=u64::MAX、expires=0 或 u64::MAX、0 尺寸、4097 尺寸、RGBA 少/多 1 字节、小预算 1024 下 64×48 超预算；同样列表错误后同一 child 仍成功，且预算恰好 1024 的 16×16 帧被接受。
- 预派发 cancel：abort（kill+wait、alive=false）→ Err(Cancelled)；测试确认 lifecycle 无 detect 事件、无新 ready、之后 detect 立即 WorkerExited。
- **expiry 半开：now_ms() >= expires_at_ms 即过期。** 预派发 expiry 在 base64/JSON 编码与任何 stdin 写入之前返回 Ok(DetectorOutcome::Expired{request_id, generation, expires_at_ms 回显请求, reason:"expired_before_dispatch", observed_at_ms:Some(now)})，无 objects、无 signal_payload；**不 poison**，同一 child 随后 fresh 请求成功，lifecycle 仅记录 fresh 请求（过期请求从未编码/派发）。测试用 expires=捕获的 wall_clock_ms() 命中恰好/已到期边界。
- 编码：type=detect、request_id、generation、expires_at_ms、image{format:"rgba8",width,height,data:标准带 padding base64}，只此 5 个顶层键/4 个 image 键；自实现 base64 经 RFC 向量单测（含 0..255 全字节）。未直接用可选 base64 crate（默认 feature 关闭也可编译本模块）。**编码期取消（N3 修复）**：base64 循环每 4096 个 3 字节块（12 KiB 输入）轮询一次 cancel，取消则返回 Cancelled 并 abort；JSON 生成后再检查一次 cancel，然后才交给 writer thread（编码期间翻转的取消不会派发任何字节）。单测验证大帧编码本身触发多次取消轮询；集成测试用“第一次预派发检查为 false、编码内第一次轮询为 true”的闭包确认无 detect 生命周期事件且 handle 被 poison。
- **硬 deadline 的 post-check（B1 修复）**：同一个 check_wait_boundary（cancel 优先，then now>=deadline → Timeout{phase,timeout_ms}）在每次“看似成功”的边界之后都再执行一次：(a) recv_line 在 recv_timeout 返回 Line 或 TooLong 后先经 resolve_read_event 复核 cancel 与 now>=deadline（startup 握手与 detect 共用）；(b) write_request 收到 done_rx 的 Ok(Ok(())) 后复核；(c) wait_for_response 在 JSON 解析/object 判定后、status 解释前复核，并在 parse_result 完成后再复核（因此晚到的 Detected、Expired、Refused 或顶层 error 都归 Timeout{phase:"detect"}）；(d) 启动 ready 校验通过后也再复核 startup deadline。`recv_timeout` 因调度/计时粒度在截止后返回已排队消息时不再可能被当成成功；所有 Timeout 仍由 detect 的 Err 路径 abort kill+poison。回归：--result-busy-ms 82 / request_ms=80 的合法 ok 6 次全部 Timeout("detect")+poison；--ready-at-unix-ms = now+startup_ms+2 的合法 ready 3 次全部 Timeout("startup")；纯函数单测对 startup 与 detect 的已过期 Line/TooLong 都断言 Timeout，未来 deadline 的 fresh Line 才接受。
- 写：专用 writer thread + oneshot done channel，把整行（最大约 4/3×24 MiB ≈ 32 MiB 的 base64 + JSON）write_all+flush；主线程每 ≤20 ms 轮询 cancel 与共享 deadline（request_ms 覆盖写+读）。即使子进程从此不读 stdin、管道写满，写阶段也在 deadline/取消时返回 Timeout{phase:"request_write"} 或 Cancelled，不阻塞调用者（实测 1024×1024 帧 5.6 MB 行 + fake --mode no-read，request_ms=250 超时 / 150 ms 取消均 <2 s 回收）。写完的 Ok(Ok) 也做 post-check（见上）。
- 读（单行 + 队列双重有界，B2 修复）：专用 reader thread 用 BufReader::fill_buf 借阅字节，每行只在 max_response_bytes 内累积；无换行的超限行立即发 TooLong 事件并停止该线程，不继续增长缓冲；主线程收到即 InvalidWorkerResponse("… exceeds max_response_bytes N") 并 kill+poison，而不是等到 request 超时（测试 --oversize-bytes 5000 / cap 1024 在 <2 s 内拒绝）。
  - **stdout 事件队列从无界 mpsc::channel 改为 `sync_channel(READ_QUEUE_CAPACITY=1)`**：最多 1 条已解析行排队；队列满时 reader 阻塞在 SyncSender::send，停止继续读 stdout，手里最多再持有 1 条正在入队的受限行；子进程随后被 stdout 管道背压阻塞。因此桥内存对 stdout 洪泛的界是 O(max_response_bytes)（约 2 条上限 + 管道 + 当前解析缓冲），而不是 O(子进程输出总量)。
  - 洪泛回归（默认 bridge target）：fake 首个正常 ok 后立即写 250,000 条约 1.1 KiB 的合法 JSON expired 行（空格填充，总计约 275 MB，每条远小于默认 1 MiB 上限）。修复后测试实测桥进程 working set：spawn 后 8,171,520 B → 洪泛 800 ms 时 8,970,240 B，delta 798,720 B（约 0.76 MiB；测试硬阈值 <96 MiB；单测日志用 eprintln 输出该证据）。旧无界队列曾测到 282 MiB。
  - 队列中残留的一条 flood 行（echo 旧 request_id）在下一请求时必须按 echo/schema 校验拒绝为 InvalidWorkerResponse 并 kill+poison；之后 detect → WorkerExited。洪泛期间 reader 阻塞在 send 时，Drop/abort 先丢 Receiver 释放 reader 再 join，不会卡死（测试 drop 有界 <3 s）。
  - 洪泛期间超时/取消：首个 ok 后子进程被 stdout 背压卡住不再读 stdin；第二个 1024×1024（约 5.6 MB 行）请求在写阶段分别以 request_ms=250 → Timeout{phase:"request_write"}、150 ms 翻转 cancel → Cancelled 返回（均 <2 s），abort 丢弃 rx/kill/wait 后 reader/writer 线程退出，后续 detect→WorkerExited，Drop <3 s（测试 timeout_and_cancel_reclaim_a_worker_whose_stdout_is_flooding）。
  - 容忍 CRLF、跳过空行；UTF-8 失败/JSON 失败 → InvalidWorkerResponse。EOF/崩溃 → WorkerExited{code,stderr_tail}。挂起响应在 request_ms 后 Timeout{phase:"detect"}，cancel 每 ≤20 ms 中断为 Cancelled（fake --mode hang 30 s sleep 下实测均 <2 s 回收并 poison）。
- 任何在写/读尝试中的 Err（Cancelled、任一种 Timeout、WorkerExited、InvalidWorkerResponse、Refused、worker 顶层 error）→ abort()：drop writer sender、drop rx receiver（唤醒可能阻塞在队列 send 的 reader）、child.kill()、child.wait() reap、alive=false；之后该 handle 永远 WorkerExited，无自动重试/重启/替换 child。成功 Ok(Detected|Expired) 不 abort。
- stderr：专用线程持续排空子进程 stderr（每次 4 KiB read；避免 noisy child 阻塞在全管道上），但只保留最后 20 个非空行、每行前 240 字符；其余丢弃，内存有界。仅在 WorkerExited.stderr_tail（以 " | " 连接）或 message 中用作诊断。测试 --stderr-bytes 200000：200 KB 单行洪泛 + 尾标记 + crash marker 下 spawn 仍成功、最终 stderr_tail 含截断 flood/tail/crash 标记、单行 y 数 ≤240；ASCII 测试总长 ≤5000 字节，通用上限是 20×240 字符（Unicode 最坏约 19 KiB 字节量级，仍是常量）；普通 crash 给出 code=Some(7) 与 fake-stderr-marker。
- Drop：未 poison 时先经 writer 发 {"type":"shutdown"}\n，最多等 500 ms 写完成；若写完，再最多轮询 500 ms 等子进程退出；仍活着则 kill+wait；poison 时直接丢弃 writer；随后先 drop 残余 writer/rx（释放可能阻塞在 send 或管道 I/O 的线程），再 join writer/reader/stderr 线程。测试 --shutdown-marker 在 drop 后文件出现 {event:"shutdown",pid}；--mode no-read 的子进程 Drop 在 3 s 内返回（实际约 500 ms grace 后 kill）。

### 9.4 响应校验、结果与错误（严格/宽松边界）

- 响应行解析：UTF-8 → serde_json → JSON object；**解析后先做 deadline/cancel post-check**（晚到的任何可解析行都归 Timeout）；type 必须为 "result"（post-ready 的 startup_error、顶层 error 或其它 type → InvalidWorkerResponse）。worker 顶层 error 的 code 经 is_valid_code 校验（1..=96 个安全字符），非法/超长替换为固定 `invalid_worker_error`；message 先截到 200 字符；DetectorError::message() 再统一截到 1024 字符（N1 修复；异常测试的 200,000 字节 code + 1,000 字节 message 得到 <1024 字符且不含 code 原始字节的错误消息，并 poison）。随后所有 status 都先核对回显 request_id（字符串）、generation（整数）、expires_at_ms（整数）与请求完全一致；不一致/缺失/类型错即 InvalidWorkerResponse 并 poison。status 只接受 ok、expired、refused；其它/缺失 → InvalidWorkerResponse。
- ok 响应：
  - 顶层必须**恰好**含 11 个字段：type、status、request_id、generation、expires_at_ms、completed_at_ms、width、height、objects、latency_ms、memory。缺失/多余（如 extra_top_level 的 pixels）→ InvalidWorkerResponse。
  - width/height 为整数且必须等于请求尺寸；completed_at_ms 为无符号整数；latency_ms 为有限 f64 且 >=0。
  - memory 必须是 object，必含 budget_mib、peak_allocated_mib、allocated_mib、reserved_mib、free_mib：budget_mib==配置 budget；其余 4 个有限且 >=0；peak_allocated_mib/reserved_mib <= budget+0.05 MiB，否则 poison。memory 内额外诊断字段忽略。
  - objects 必须是数组且 len <= config.max_objects（fake too_many_objects 的 33 条超 32 即拒）。0 条合法（空结果仍是 ok）。
  - 每个对象必须**恰好**含 label、label_id、confidence、bbox 四个键（object_extra_field 的 pixels 拒绝）。label 非空且 ≤64 字符，必须与内置 91 槽 COCO 表中该 label_id 的规范名**逐字节相等**（不接受大小写变体，未知 label 或 label↔label_id 不一致拒绝）。label_id 为整数 0..=90 且不在占位槽 [0,12,26,29,30,45,66,68,69,71,83]（__background__/N/A 一律占位拒绝；不是只查名字）。
  - confidence 必须为 JSON 数字转成的有限 f64 且在闭区间 [0,1]；NaN/Infinity 字面量由严格 serde_json 解析直接拒绝（invalid_json 路径），坏 JSON 同样是 invalid_worker_response。confidence 序列必须**非递增**（逐项 <= 前一项；**并列允许**，不是严格降序）；confidence_increasing（交换前两条）拒绝，confidence_tie（前两条同为 0.74）接受并可作为成功结果继续用同一 child。桥不重复强制 confidence>=min_confidence（阈值过滤是 worker 责任；避免对 4 位小数舍入/非默认阈值的边界过度约束）。
  - bbox 必须恰为 4 个 JSON 数字且全部有限；严格满足 0 <= x1 < x2 <= width 且 0 <= y1 < y2 <= height（xyxy、左上原点、原图像素）。不做 epsilon 容差、不夹取：反序/零面积/负值/越界/3 个或 5 个坐标一律 InvalidWorkerResponse。与 Python protocol 的渐近定义一致：worker 已把 raws 夹到边界并按 2 位小数舍入后严格自检；桥校验的是最终 wire 值。
  - 若 completed_at_ms >= request.expires_at_ms：协议要求成功必须严格 before expiry，这是坏的 ok envelope → InvalidWorkerResponse 并 poison（fake completed_after_expiry 测试）。校验完对象后才检查交付时间：若桥的 wall_clock_ms() >= expires_at_ms（响应合法但到得太晚），返回 Ok(Expired{reason:"expired_on_delivery", observed_at_ms:Some(now), echo})，**丢弃全部 objects**、signal_payload 为 None，**不 poison**，同一 child 的下一 fresh 请求成功（fake --hold-result-ms 1500 / expires=now+1200 确定性测试；第二请求同 PID）。任何对象 schema/数值问题即使对象迟到也先 poison（fail closed）。
- expired 响应：顶层必须恰好含 type、status、request_id、generation、expires_at_ms、reason、observed_at_ms；reason 只允许 expired_before_inference 或 expired_after_inference；observed_at_ms 为整数且 >= expires_at_ms（半开观察一致性）；若带 objects/completed_at_ms/width 等任何额外字段 → InvalidWorkerResponse 并 poison（fake expired_with_objects 测试）。合格时返回 Ok(DetectorOutcome::Expired{...})，无 objects、signal_payload None；**不 poison**，同一 child 可继续（fake --expire-after-inference 连续两个请求均 Expired，lifecycle 同 PID 两次 detect）。
- refused 响应：顶层必须恰好含 type、status、request_id、generation、expires_at_ms、code、message、cpu_fallback、retry_local（9 键）；code 1..=96 个安全字符；message 为字符串（截到 512）；cpu_fallback 与 retry_local 必须是布尔 false（若报 true → InvalidWorkerResponse，不信任 CPU 回退声明）。合格时返回 Err(DetectorError::Refused{code,message})，engine code/message 保留；**桥对所有 Refused 都 kill+poison**（即使 invalid_engine_output 在 worker 内本可继续服务）——fail closed、无自动重试；之后 detect 立即 WorkerExited。测试 --mode refuse 的 cuda_oom / vram_budget_exceeded（is_resource_refusal=true）与 invalid_engine_output / worker_internal（false），code()/message() 保留引擎 code。
- 结果校验测试覆盖的 fake anomaly（全部必须 invalid_worker_response 并 poison，随后 WorkerExited）：malformed envelope 13 种 = invalid_json、unknown_status、wrong_request_id、wrong_generation、wrong_expires、wrong_dimensions、missing_objects、missing_width、missing_echo、wrong_type、extra_top_level、completed_after_expiry、expired_with_objects；对象/数值 15 种 = bad_confidence、nan_confidence、inf_confidence、negative_confidence、bbox_reversed、bbox_out_of_bounds、bbox_zero_area、bbox_wrong_length、unknown_label、placeholder_label、label_id_mismatch、case_label、object_extra_field、too_many_objects、confidence_increasing。正向 tie 与连续两请求见 §9.6。
- 边界说明：响应 JSON 的重复键未额外拒绝（serde_json 取后值；桥只使用经过上述逐字段校验的值；请求由桥生成，无重复键）；top-level 与 objects 严格 exact-key，memory/vram/warmup 内未知诊断字段容忍；ready 未知额外字段容忍。worker 的顶层 error 文本不直接作为成功的任何字段。

### 9.5 signal_payload()：仅供未来 Host operator 的脱敏形状

- 仅 DetectorOutcome::Detected 返回 Some(Value)，Expired（包括过期后丢弃 objects）返回 None。形状固定为：

~~~json
{"kind":"detector.result","operator":"local_detector.ssdlite320",
 "generation":12,"expires_at_ms":1798631271077,"width":640,"height":480,
 "objects":[{"label":"cell phone","confidence":0.91,"bbox":[16.0,7.0,35.0,32.0]}]}
~~~

- 顶层恰好 kind/operator/generation/expires_at_ms/width/height/objects；每个对象恰好 label/confidence/bbox（**不含 label_id**）。不包含 pixels/base64/weights/path/request_id/completed_at_ms/latency_ms/memory/worker 版本或任何内部 timing/diagnostics；测试断言精确键集以及序列化串不含 warm-1/warm-2（request_id）、label_id、latency、memory、completed_at_ms、base64、pixels、weights、仓库路径片段。signal_payload 只是候选形状，第二阶段不发布信号、不接 Host operator、不判断权限或场景 generation。**第三阶段（§10）在测试 target 的 in-process Program 示例中由 Host 真实 commit 此 payload 到 Signal listener；仍无生产 operator 注册/默认启用，payload 形状未变。**

### 9.6 确定性测试、命令与实测计数

- 命令（worktree 根目录）：
  - cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_detector_bridge → **27 passed; 0 failed; finished in 3.43s**（B1/B2 修复后实测；再重跑 3.49s）（cargo test 默认并行测试线程安全；该 target 无进程级 env 改写）。
  - cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_detector_env → **1 passed; 0 failed; finished in 0.13s**（独立单测 target，唯一测试内临时改 env 并在 spawn 返回后立即恢复）。
  - cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --lib local_detector → **7 passed; 0 failed; 383 filtered out**（base64 向量、wall clock、COCO 表 91/80 形状、显式 cuda index 解析、env 过滤纯函数，以及新增的 startup/detect 晚醒 Line/TooLong 边界、编码期取消轮询 2 个单测）。
  - 组合 --test local_detector_bridge --test local_detector_env 重跑通过；cargo clippy --all-features --tests 对 local_detector 模块/targets 无 warning/error；cargo check --all-features --tests 无 local_detector warning（仓库既有的 7 个 lib warning 与 2 个 hr-host warning 是原有代码，未改）。
- local_detector_bridge.rs 的 27 个测试（全部真实 python fake_detector_worker.py 子进程，无 torch/GPU/权重/网络；dummy weights 指向 tracked 的 model-manifest.json，fake 只接受并忽略）：
  1) ready 配置回显/默认覆盖与 config()；2) 19 种 bad-ready（含 bare-cuda）+ device_index 不一致拒绝（并依赖 abort 的 kill+wait）；3) 4 种 typed startup refusal 的引擎 code/message/details/exit_code 与 resource 分类；4) startup timeout、startup cancel、预置 cancel、静默退出无 ready 的 WorkerExited；5) 连续两请求同 child + 对象/回显/内存字段校验 + signal_payload 脱敏形状（同 PID/仅一次 ready/两个 detect 事件）；6) 阈值 0.5、max_objects=2 的转发与截断；7) confidence_tie 接受且同一 child 继续可用；8) 预派发半开 expiry 不派发且同一 child 继续成功；9) worker expired（--expire-after-inference 两次）无 objects、不 poison、同 PID；10) --hold-result-ms 的 delivery-time expiry 丢 objects 且同 child 下次成功；11) malformed envelope 13 种 poison；12) 对象/数值 15 种 poison；13) 4 种 refused code 的 typed Refused+poison；14) 预派发 cancel 不派发并 poison；15) crash：WorkerExited code=7 + stderr marker；16) stderr 200 KB 洪泛被排空且 tail ≤5000 B/单行截断；17) stalled stdin write（timeout 250ms phase request_write、cancel 150ms）+ hanging response（timeout 250ms phase detect、cancel 150ms）均回收并 poison；18) --oversize-bytes 5000 / cap 1024 在读取中立刻拒并 poison；19) 本地非法请求集（16 类）全部 InvalidRequest 不派发且同一 child 后成功 + 预算恰好等于 cap 的帧被接受；20) 13 种非法配置 spawn 前 InvalidRequest；21) Drop shutdown marker + --mode no-read 下 Drop 有界（<3 s）。
  22) **B1 startup**：--ready-at-unix-ms 使合法 ready 在 startup deadline 后 1–2 ms 到达（startup_ms=400），连续 3 次均 Timeout{phase:"startup"} 且耗时 <2 s、budget 被消耗，不返回 Ok；23) **B1 detect**：--result-busy-ms 82 / request_ms=80 使合法 ok 结果晚到约 2 ms，连续 6 次均 Timeout{phase:"detect"}、poison（再次 detect→WorkerExited），绝不 Detected；24) **N3**：编码内第一次 cancel 轮询翻转（字节计数闭包）→ Cancelled、lifecycle 无 detect、poison（同时单测验证编码器每 12 KiB 轮询）；25) **N1**：top_level_error_big_code（200,000 B code + 1,000 B message）→ invalid_worker_response、message() <1024 字符含 invalid_worker_error 且不含 A 串、poison；26) **B2 内存/poison**：250,000 条合法大小行洪泛后 working set delta 仅 798,720 B（<96 MiB 阈值；旧版曾 282 MiB），残留 flood 行不能作为新请求响应（echo 不匹配）→ invalid_worker_response+poison，Drop <3 s；27) **B2 超时/取消回收**：洪泛使子进程 stdout 背压阻塞后，第二个 1024×1024 请求分别以 request_write Timeout(250ms) / 150 ms 取消结算（均 <2 s）、poison、Drop <3 s。
- local_detector_env.rs 单个测试在真实子进程上通过 --dump-env 证明：PATH/SYSTEMROOT/TEMP/TMP、允许的 TORCH_HOME、CUDA_VISIBLE_DEVICES、CUDA_PATH_V12_6、PYTHONIOENCODING、PYTHONUTF8 存在且各自唯一；HR_LOCAL_DETECTOR_TEST_SECRET_CANARY、DEEPSEEK_API_KEY、OPENAI_API_KEY、HF_TOKEN、HTTP_PROXY、PYTHONPATH、PYTHONSTARTUP、PYTHONHOME、PYTHONUSERBASE、CARGO_*、RUSTUP_HOME 均不存在。
- Python 默认套件在给 fake 加默认关闭钩子后重跑：**Ran 71 tests in 7.275s / OK (skipped=6)**；默认行为与计数未变。所有 Rust 默认测试不需要 GPU、网络、真实权重或 Pillow。
- 未在默认套件跑全仓库所有 integration targets；只跑上述 detector-focused targets + lib 模块单测 + Python detector suite（改动仅 lib.rs 一行模块声明，未触碰其它模块）。

### 9.7 可选真实 GPU 桥 smoke（#[ignore]，外部 env）

- 命令见 §8 #7：需同时设置 HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1 与 HR_LOCAL_DETECTOR_WEIGHTS=<外部 cache 的 pinned .pth>；可选 HR_LOCAL_DETECTOR_BRIDGE_EVIDENCE_OUT=<外部 scratch JSON>。未设/文件不存在时测试显式失败并给说明；默认 cargo test 不运行（#[ignore]）。
- 测试内容：用 Pillow 的 make_fixture.py 把程序化 640×480 卡通图渲染到系统临时目录，读取 synthetic_detector_scene.rgba8 到内存后立刻删除目录；不改仓库图/权重。通过 DetectorWorker::spawn 一次真实 CUDA worker（tools/local_detector/detector_worker.py，vram_budget 512，startup_ms=180_000，request_ms=60_000），ready 经 §9.2 全部校验，然后在同一 child 上顺序 detect 两次（generation 1/2，expires now+120s），每次断言 Detected、echo、尺寸、completed<expires、对象/框/非递增 confidence、至少命中 cell phone、signal_payload 脱敏。证据 JSON 只写到外部 scratch，未提交（Python 的 evidence 审计固定只允许既有两份文件，故不新增文件）；输出不含像素/base64/路径/权重/request_id。
- 本次实测（2026-12-30，Windows 11，RTX 4060 Laptop GPU 8GB，Python 3.14.4，torch 2.14.0.dev20260613+cu126，torchvision runtime 0.29.0.dev20260613+cu126 / dist 0.27.0+cu126，CUDA 12.6，debug build）：**1 passed; 0 failed; finished in 14.00s**。单次观察，不是 SLA：
  - spawn_wall_ms=12674.843（bridge spawn→ready，包含 Python/torch 导入、装载、warmup；比第一阶段 collector 的 5966.16 ms 慢，冷热/环境波动大），load_ms=658.03，warmup.ms=1474.316；ready：device cuda:0，engine 与 sha 匹配 pinned，budget 512，vram allocated 13.34 / reserved 80.0 / peak 42.76 / free 7008.0 / total 8187.5 MiB。
  - run0：labels ["clock" 0.5463 bbox [88.87,125.36,247.09,286.96], "cell phone" 0.356 bbox [272.88,120.02,383.29,346.92]]；latency_ms=54.838；bridge wall_ms=128.505（含 base64 编码、管道、解析）；object_count=2；memory allocated 16.87 / peak 32.09 / reserved 80.0 / free 7008.0。
  - run1：同一图同一结果（labels 同上，clock 0.5463、cell phone 0.356）；latency_ms=39.201；wall_ms=135.899；object_count=2；completed_before_expiry=true；同一 child（spawn_count=1、runs_detected=2、respawn_between_requests=false）。
  - 最终代码同命令二次重跑（缓存较热）：**1 passed; finished in 6.87s**；spawn_wall_ms=5654.689，load_ms=289.81，warmup.ms=617.358；wall_ms=[106.890,125.313]，latency_ms=[46.578,37.362]；仍是同一 child 2 连 detect、相同 2 个对象（clock 0.5463、cell phone 0.356），运行期显存/对象框一致（未另行打印完整第二次 JSON，仅在外部 scratch）。同一代码两次 spawn_wall_ms 5.65 s vs 12.67 s 说明启动数字冷热/环境波动大，不是 SLA。
  - 该卡通图把篮球误判为 clock；仅证明真实 worker 经桥的 ready/schema/两连 detect/脱敏管线，不证明 UI 精度、吞吐、稳态显存或并发。真实 GPU 的取消/超时/delivery-expiry/poison 未实跑（由 fake 钩子与单测覆盖）；真实 GPU 仅成功路径两连请求。
  - **B1/B2/N1/N2/N3 修复后的最终代码重跑**（同一命令、debug、同机）：**1 passed; 0 failed; finished in 12.03s**；spawn_wall_ms=10635.401，load_ms=637.88，warmup.ms=1883.099；wall_ms=[181.412,129.043]，latency_ms=[111.036,39.068]；同 child spawn_count=1、runs_detected=2，仍为 clock 0.5463 + cell phone 0.356 两对象，ready 校验（含显式 cuda:0 索引绑定）通过。再次说明启动时间冷热/环境波动大（历史 5.65/12.67/10.64 s 单次观察），不是 SLA。

### 9.8 安全边界、仍未做与已知限制

- **第二阶段结束时仍未接 Host/Trigger/ProgramCtx（第三阶段更新见 §10）**：本阶段没有 Host operator、Trigger 配置、ProgramCtx 调用点、权限/授权、场景 generation 绑定、帧证据 age 权威检查、上层 cancel 注册、detector.result/detector.failed 信号发布或消费方；没有修改 kernel/src/host/mod.rs、triggers.rs 或生产默认。generation 与 expires_at_ms 只是回显 token 与本地半开过期门，**不是授权/新鲜度权威**；未来 Host/ProgramCtx 必须独立检查帧证据 age、scene generation、live permission、取消与消费者自身 generation/expiry。**第三阶段更新（§10）**：只在新增的 `kernel/tests/local_detector_operator.rs` 中把 `DetectorWorker` 接入真实 Host/ProgramCtx/Trigger 作为测试示例，由 Host commit 时独立检查并拒绝过期/scene stale/撤销 SIGNAL 的出站 signal；仍没有生产 operator 注册、默认启用或 `kernel/src` 生产修改。generation 与 expires_at_ms 仍是回显 token 与本地半开过期门，不是授权/新鲜度权威。
- **Python child 不是沙箱**：与调用用户同权限，可读该用户可读文件、site-packages 与显式 weights；worker_script/python/weights/extra_args 是可信配置，只运行审阅过的 worker。env 白名单、stdin/stdout 有界行、kill/reap 只缩小意外继承与资源滥用面；不做 OS 权限隔离、文件/网络隔离或防火墙。--weights 的 pinned SHA 校验由 worker 完成，桥只在 ready 核对 model_sha256/weights_bytes；桥自身从不打开权重文件（fake 测试的 dummy 路径不被读取）。
- **无自动重试/重启/池**：任何 Err（包括 Refused、Timeout、Cancelled、InvalidWorkerResponse、WorkerExited）都 poison 同一个 handle；调用者需要显式创建新 worker。is_resource_refusal() 只把 CUDA/VRAM 策略/资源 code 分类，供上层自行决定是否走显式配置的回退；桥绝不静默 CPU 重试。没有空闲 TTL/常驻池/预热复用/并发/批处理；同一 DetectorWorker 串行，不能并发 detect（&mut self）。worker 本身无内部请求超时/取消令牌；超时/取消由父进程 kill 直接 child 完成，会丢失该次在途结果，不保证 GPU 侧清理时机。
- **取消/超时回收（B2 修复后）**：abort 先 drop writer 与 rx（释放阻塞在 sync_channel::send 的 reader），再 kill/reap 直接 child；Drop 在 join 前也 drop rx。洪泛背压期间 reader 不会卡死 Drop；子进程被 stdout 洪泛阻塞时，timeout/cancel 仍按 request_write/deadline 结算（测试 27）。abort 仍只 kill/reap 直接 child，不枚举/杀进程树或孙进程；worker 当前不派生子进程，但若替换为会派生子进程的 worker，孙进程可存活/持有管道，Drop 的线程 join 可能被拖住。测试只从调用耗时、lifecycle、marker、working set 和后续 WorkerExited 观察回收，未用 OS 进程表断言特定 PID 已消失（实现调用 Child::kill + Child::wait）。
- **协议严格度的已知取舍**：响应行重复键未额外拒绝（serde_json 后值生效；所有取用字段仍逐项校验）；请求由桥生成且无重复键。top-level ok/expired/refused 与 objects exact-key；ready 与 memory/vram/warmup 内额外诊断字段忽略以保留向前兼容。桥不重复校验 confidence>=min_confidence、不重复检查 objects 的 labels 精度/阈值；它强制有限 [0,1]、非递增、label↔id 表对应、严格框、数量上限与预算。**device 必须显式 cuda:<digits> 且等于 device_index（N2 已收紧；裸 cuda 拒绝）**；真实/fake worker 都发 cuda:n。错误 message() 统一 ≤1024 字符；顶层 error code 非法/超长替换为 invalid_worker_error（N1）。
- **平台/构建**：只在 Windows x86_64 实测（Rust 1.96.0 / cargo 1.96.0，debug）；Linux/macOS 未测，POSIX env 名与标准 API 理应可用但未验证（包括 B2 的 sync_channel/Receiver-drop 语义在 Unix 上未实测）。异步/多线程调用未测（类型系统禁止同一 worker 并发 &mut）；只验证单个 bridge worker。
- **真实 GPU 范围**：§9.7 为 debug 单机多次单 run（含修复后 12.03 s 重跑）；未测长稳、显存漂移、热节流、多 worker、并发、其他 GPU、OCR/ASR 共驻、真实 GPU 上 cancel/timeout/crash/refusal；延迟/启动数字不是保证。默认 startup_ms=60_000 覆盖历史 5.65–12.67 s 观察，但冷启动曾见 ~47 s（第一阶段开发观察）；超时/过短可显式调大。
- **时钟**：expiry 仍用墙钟 epoch ms；系统时钟回跳会延长窗口。过期只是本地新鲜度门，最终权威仍应是未来 Host 的证据 deadline/scene generation。

## 10. 第三阶段：真实 Host + Trigger 的 in-process operator 示例（仅测试 target）

**Status: test-only example on local branch. 仅新增 [local_detector_operator.rs](../kernel/tests/local_detector_operator.rs) 与本文档本节；未改 `kernel/src/local_detector.rs`、`kernel/src/host/**`、`kernel/src/triggers.rs`、OCR 或生产默认，也未注册任何生产 operator、未默认启用。** 这是可运行集成测试与调用示例：示例 Program 体写在测试文件内，走仓库公开 Host API（`Host`/`HostDeps`/`ProgramRegistry`/`ProgramCtx`/`TriggerConfig`/`RecordingDevice`/`ManualClock`/`ScriptedTransport`），不新增生产入口。

### 10.1 调用链、调用者与权限

~~~text
RecordingDevice 脚本帧(64x48 RGBA8) + ManualClock
  → Host::step → change_watch (FrameChange Trigger, raw feed, max_age, Standard noise)
  → Host 派发 in-process Program (Body::Thread; ProgramSpec id=0x0d01 entry "detect"; Rights::ALL)
  → ctx.change_frame()   [Host gate: RUN|VIEW|CAPTURE; raw/Device feed; scene epoch/generation; max_age]
  → Arc<StoredFrame>{width,height,pixels RGBA8,sequence,captured_us,encoded=false,scene}
  → DetectorWorker::spawn(fake_config, Some(&cancel_probe))    // real Python fake child
  → request_id="detector-<frame.sequence>"; generation=frame.sequence;
    expires_at_ms=wall_clock_ms().saturating_add(ttl); frame=DetectorFrame{width,height,rgba:&frame.pixels}
  → worker.detect(&request, Some(&cancel_probe))               // stage-2 bridge validation + half-open TTL
  ├─ Ok(Detected{..}) → outcome.signal_payload() → ctx.signal("detector.result", payload)
  │     → Host commit gate (frame evidence deadline / scene generation / live SIGNAL)
  │     → Trigger{SourceKind::Signal{name:"detector.result"}} → listener Program 0x0d02 "listen"
  ├─ Ok(Expired{reason,generation,expires_at_ms,..}) → ctx.signal("detector.failed", {code:"expired",message:reason,...})
  └─ Err(error) → ctx.signal("detector.failed", {code:error.code(),message:error.message() 截断240无控制字符,...})
        → Trigger{SourceKind::Signal{name:"detector.failed"}} → failed listener Program 0x0d03 "listen"
取消：revoke RUN → ctx.cancellation().cancelled() → detect 的 cancel_probe → bridge kill/reap → Err(Cancelled) → 无 signal
~~~

- **调用者/身份**：唯一调用者是注册在 `FrameChange` Trigger 上的 in-process Program（`SourceKind::FrameChange`，普通 `Ring::Reactor`，`Rights::ALL`；无特权）。下游 listener 由 `SourceKind::Signal{name:...}` Trigger 启动，listener 的 `ctx.sender()` 等于 detector 源 Trigger 的 Handle（不是 Program id），`ctx.args()` 是 signal payload；happy path 测试断言 `received[0].0 == Some(source)`。
- **权限**（测试用真实 Host/kernel 路径，不绕过）：
  - `ProgramCtx::change_frame()` 走 Host `program_change_frame`（`kernel/src/host/change_watch.rs`），要求 live `RUN|VIEW|CAPTURE`、`feed.scale == Scale::Device`、`formats` 含 `"raw"`、帧 scene == `scene.epoch`、geometry/尺寸匹配、字节数不超限，并以 source config version/match stopped/expired 等检查；成功读取才绑定 round evidence。happy path 断言实际读到 64×48、`pixels_len==64*48*4`、`encoded==false`、`sequence==frame.change frame_seq`。
  - `ctx.signal(name, payload)` 走 Host runner 的 `ProgramRequest::Signal` 与 `kernel.program_signal`：要求 `accepting` turn、live `RUN|SIGNAL`、`can_execute`、signal payload 大小限制；若该 round 已读帧，先过证据 gate（见 §10.2）。成功返回 `Ok(delivered)`，delivered 是启动的子轮数。
  - **中途撤销 SIGNAL**：marker 证明 worker 在 detect 睡眠时，`kernel_mut().revoke(None, source, Rights::SIGNAL, |_,_,_| true)` 只移除 SIGNAL；测试断言 `SIGNAL==false`，`RUN/VIEW/CAPTURE==true`（读帧 gate 仍满足）。worker 正常返回 `Detected`，`ctx.signal("detector.result", payload)` 返回 `Ok(0)`（不是 Err）；listener 未启动、`kernel.state(listener).fires()==0`、failed listener 0；`refused_events`（`EventKind::Other("intent.refused")`）为空——该权限路径由 kernel `program_signal` 直接返回 0 个子轮，不产生 stale evidence 审计事件。
  - **取消**：marker/ready 后 `kernel_mut().revoke(None, source, Rights::RUN, |_,_,_| true)` 触发 round cancellation token；示例 Program 把 `ctx.cancellation()` 的 `cancel_probe` 同时传给 `spawn` 与 `detect`。测试断言 stage 进入 detect（cancel_phase=="detect"）、`DetectorError::Cancelled`、无任何 signal、listener0、`ProgramCancelled` + `RoundAborted` 事件、marker PID 消失、撤销到退出 < 2 s（实测 3.80–29.24 ms，最终验证 11.17 ms，对比 fake 的 5 s sleep）。
- **无额外设备动作**：测试断言 happy path/GPU `world.device.acts()` 为空；example 只做 observation 与 signal，不点击/不写设备。

### 10.2 过期、场景 generation 与拒绝证据

- **Host 证据权威（独立于本地 TTL）**：`change_frame` 成功后 Host 绑定 round evidence `captured_us`/deadline（`captured_us + min(latest.max_age_ms, validity.max_age_ms)*1000`）与 issuance generation。`ctx.signal` 进 Host 时先检查 `program_evidence_live`（deadline 半开：`now >= deadline` 即 stale；scene generation 必须等于 evidence generation，且 change sample 未移动）。拒绝时 `ctx.signal` 返回 `Ok(0)`，Host 发 `EventKind::Other("intent.refused")`，`trigger == Some(source)`，`data` 恰为 3 键 `{"seq":<call>,"op":"signal","reason":"stale_frame_evidence"}`（不含 name/payload）；不查找 subscriber、不启动子轮。
- **Host 帧证据过期测试**：fake `--delay-ms 300 --start-marker`，trigger `LatestWindow.max_age_ms=300`；marker 后 `world.clock.advance(350*1000 us)` 并 `host.step`。worker 最终返回合法 `Detected`（trace.detected==1），但 `trace.signals==[("detector.result",0)]`，result/failed listener 均为空，`refused_events.len()==1` 且 data 3 键/`op=="signal"`/`reason=="stale_frame_evidence"`；无重试。
- **Scene generation stale**：worker in-flight（marker + `--delay-ms 300`）时 `RecordingDevice.push(DeviceMessage::Event(adapter::Event{kind:Scene, epoch:Some(old_epoch+1), revision:Some(2), data:{...scene...}}))`；Host 步进后 `scene.generation > old_generation` 且 `epoch==old_epoch+1`。worker 的旧 generation `Detected` 仍被算出（trace.detected==1 / payload 有旧 generation），但 `ctx.signal` delivered 0、listener0。**断言收紧**：该 source 的 `refused_events` 总数恰 1（不是只断言过滤后的 stale 数），唯一条即 `reason=="stale_frame_evidence"`、`trigger==Some(source)`、`round==Some(old_round)`（old_round 是场景切换前读取该帧的活动 round）；`changes_before_move` 恰 1 条且 `epoch==old_epoch`、`frame_seq==frame_seq_before_move`；场景切换后 `scene.generation==scene_generation_after_move>old_generation` 且保持不变；`trace.frames` 恰 1（无新 generation 帧读取）、`trace.detected[0].generation` 与 `payload.generation` 均等于 `frame_seq_before_move`。拒绝归属旧 generation 由旧 round/旧 epoch 帧/旧 frame_seq 共同证明，不靠字符串比较。
- **本地 TTL 到期（worker 已算 ok 但交付晚）**：示例 Program 在读完帧后取 `wall_clock_ms()+ttl_ms`（测试 ttl=2000ms，Host max_age=10000ms 保持新鲜），fake `--hold-result-ms 2600` 在算出合法 ok 后睡 2.6 s 且不复查 expiry；bridge 在交付时观测 `now >= expires_at_ms`，按半开 TTL 丢弃 objects 并返回 `Ok(DetectorOutcome::Expired{reason:"expired_on_delivery", generation, expires_at_ms, observed_at_ms>=expires})`。Program 不发 detector.result，改发 `detector.failed{code:"expired",message:"expired_on_delivery",generation,expires_at_ms,...}`；failed listener 1 次、result listener0、transport0、`worker_spawns==1`/`detect_calls==1`/`change_watch.emits==1`（无重试）。
- **worker 自报过期**：fake `--expire-after-inference` 快速返回 `expired_after_inference`，bridge 归一化为 Expired（无 objects）→ 同一检测器错误路径，`code:"expired"`，`message:"expired_after_inference"`，generation/expires 回显；不 poison 的语义在 bridge 测试覆盖，operator 测试只断言没有 result 信号且 failed 一次。
- **两套时钟**：Host `ManualClock` 决定 frame evidence age/scene generation（测试推进 350 ms 令 Host stale）；`wall_clock_ms()` 决定 local TTL（测试 hold 2.6 s 令本地 Expired）。二者独立；测试没有把 Host stale 伪装成本地 failed。

### 10.3 detector.failed 形状、错误映射与显式云 fallback

- 失败/过期/拒绝只发这个精确 8 键 JSON（测试断言键集与类型，任何额外字段都会失败）：

~~~json
{"kind":"detector.failed","operator":"local_detector.ssdlite320","code":"cuda_oom",
 "message":"local detector worker refused the request (cuda_oom): deterministic fake local detector refusal",
 "generation":5,"expires_at_ms":1798631271077,"cpu_fallback":false,"fallback":"explicit_cloud_only"}
~~~

- `message` 取 `DetectorError::message()`（或 Expired 的 `reason`），过滤所有控制字符后最多 240 字符（helper 单测用 400+ 个 x 和多行文本证明截断到 240 且无 `\n\r\t`）；仅诊断文本，不含 raw 像素/base64/权重/path/request_id/objects。测试除禁 `request_id` 键外，还把实际 request_id 值 `detector-<seq>` 传入安全检查并扫描整个 failed payload 字符串不得含该值（helper 单测用 `detector-42`，集成测试用各自的 `detector-<frame_seq>`）。`generation`/`expires_at_ms` 是本次请求的 frame.sequence 与 TTL 到期时刻；`cpu_fallback:false` 与 `fallback:"explicit_cloud_only"` 是策略声明——不自动转 CPU、不隐式发云请求。
- 映射（确定性测试断言）：
  - 启动拒绝 `--startup-refuse-code cuda_unavailable`：`DetectorWorker::spawn` 返回 `Err(DetectorError::StartupRefused{code:"cuda_unavailable",..})`，`worker_ready==None`、`worker_spawns==1`、`detect_calls==0`、`errors==1`；`is_resource_refusal()==true`；failed 信号 1 次，`code:"cuda_unavailable"`，message 含 `refused to start`/`deterministic fake startup refusal`。
  - 运行拒绝 `--mode refuse --refuse-code cuda_oom`：`DetectorError::Refused{code:"cuda_oom",..}`、`is_resource_refusal()==true`、detected/expired 为空、spawns==1/detect_calls==1；failed 信号 1 次，`code:"cuda_oom"`，message 与 `error.message()` 的 240/无控制字符规整结果一致。
  - `Expired`：code `"expired"`，message 为 reason；见 §10.2。
  - `Cancelled`：不发任何 signal（trace 只记录 cancelled/cancel_phase/errors=[Cancelled]），listener 0；不会伪造 failed 或 result。
- **无隐式云调用**：全部默认测试均 `world.transport.requests().is_empty()`（包括成功/过期/拒绝/启动拒绝/取消），`ScriptedTransport` 只是挂载在 `HostDeps.model` 上但无 LLM Trigger 被触发（或没有 fallback）。**显式 fallback 测试**额外注册一个 `SourceKind::Signal{name:"detector.failed"}`、`TargetKind::Llm` 的 Trigger（目标只订阅 detector.failed），配 `ScriptedTransport::repeating(TextDelta+Completed)`：refusal 下 `detector.failed` delivered==1（仅该 fallback 订阅）、transport.requests().len()==1，请求文本含 `cuda_oom`、`Local detector failed`、`cpu_fallback`、`explicit_cloud_only`、`deterministic fake local detector refusal`，不含 `input_image`/`image_url`/`base64`/`iVBOR`/`rgba8`/`data:image`；fallback trigger fires==1、change emits==1（无重试）。没有 fallback 的 refusal 测试已证 0 次请求。该测试证明“显式配置才有外部调用、且只发结构化失败”，不是生产云回退实现或真实网络调用。

### 10.4 测试替身、数据与隔离

- **真实 Python fake**：`DetectorConfig::new(tools/local_detector/fake_detector_worker.py, tools/local_detector/model-manifest.json)` — fake 只接受并忽略 `--weights`，从不读权重、不 import torch、不触网/GPU；`python_program()` 遵循 `HR_LOCAL_DETECTOR_PYTHON` 否则 `python`；`with_vram_budget_mib(512)`、`with_timeouts_ms(15_000, 20_000)`，其余默认（min_confidence 0.30、max_objects 32）。各测试通过 `extra_args` 传不同测试钩子。无进程级 env 改写。
- **Host 数据**：`RecordingDevice` 脚本化 4 张 baseline + 80 张 changed 的 64×48 RGBA8 原始帧（`Frame{format:"raw", bytes}`；`started_us=0` 使 Host 把 `captured_us` 取为当次 ManualClock `now`）；场景 viewport 64×48、`dpr=1.0`；`ManualClock::new(10_000_000)`；`change.sample_ms=50/timeout_ms=250/max_frame_bytes=8 MiB`；`HostDeps.model=Some(Arc::new(ScriptedTransport))`，若无显式 fallback 则无任何请求。
- **fake 钩子使用明细**：默认 ok（happy）；`--delay-ms 300 --start-marker <temp>`（Host 过期、scene stale、SIGNAL revoke）；`--hold-result-ms 2600 --start-marker <temp>` + 本地 ttl 2000ms（delivery TTL 过期）；`--expire-after-inference`（worker 自报过期）；`--mode refuse --refuse-code cuda_oom`（运行拒绝；fallback 测试同）；`--startup-refuse-code cuda_unavailable`（启动拒绝）；`--delay-ms 5000 --start-marker <temp>`（取消）。
- marker/lifecycle 只在 OS 临时目录（唯一 pid+nanos 文件），测试结束删除；不写仓库，不读用户截图，不提交图/权重/原始帧。fake 的固定 objects 只是确定性 fixture，不是模型输出，不据此声明精度。
- `Detected` happy path 的固定期望（64×48、default 阈值）为 5 个 fake 对象：`cell phone` 0.91 bbox [16,7,35,32]、`laptop` 0.74 [3,4,28,24]、`person` 0.61 [32,2,60,45]、`cup` 0.42 [38,26,54,38]、`book` 0.33 [6,28,22,40]（`toothbrush` 0.17 被阈值过滤）。测试断言标签、confidence 非递增、bbox、`signal_payload()` 精确键集；这些是 fake fixture，**不是真实 SSDLite 精度或 UI 结论**。

### 10.5 确定性测试清单（11 个默认 passed）

1. `detector_failed_payload_bounds_and_strips_diagnostic_text`：helper 边界——长多行诊断控制字符去除、240 字符截断、精确 8 键安全形状（非 Host 集成，但覆盖失败 shape 契约）。
2. `local_detector_change_triggers_in_process_program_and_result_reaches_signal_listener`：happy path；`FrameChange`→Program→`detector.result`→listener；断言 sender==source、payload==`Detected.signal_payload()`、generation==change `frame_seq`、`completed_at_ms < expires_at_ms`、64×48 RGBA8、ready 行（protocol 1 / engine / device cuda:0 / network local_weights_only_downloads_disabled / cpu_fallback false / budget 512）、objects 5 个 fake 标签与 bbox、无 `pixels/base64/path/request_id/label_id/timing` 等键或值、result listener fires==1、failed listener 0、device acts 空、transport requests 0。
3. `slow_detector_result_is_refused_when_change_evidence_expires`：Host 帧证据过期的 stale 拒绝（§10.2）。
4. `detector_result_from_a_superseded_scene_generation_is_refused`：worker in-flight 时 device Scene epoch+1 导致旧 generation 结果被 Host stale 拒绝；断言该源总 refused==1 且唯一拒绝 round==切换前旧 round、帧/结果 generation 为切换前 frame_seq（§10.2）。
5. `revoking_signal_mid_flight_blocks_the_detector_result_at_commit`：in-flight 撤销 SIGNAL，仅 SIGNAL 移除，RUN/VIEW/CAPTURE 仍在；detect 完成但 delivered0/listener0，无 stale audit 事件（§10.1）。
6. `local_detector_ttl_expiry_discards_objects_and_emits_only_a_safe_failed_signal`：本地 TTL delivery expiry（`--hold-result-ms 2600`），objects 丢弃、不发 result、只发安全 detector.failed（code expired / message expired_on_delivery），result listener0、failed listener1、transport0、spawn1/detect1/emits1。
7. `local_detector_worker_reported_expiry_emits_failed_without_result`：fake `--expire-after-inference` → Expired expired_after_inference → 安全 failed，无 result、无 cloud。
8. `local_detector_refusal_emits_only_a_safe_failed_signal_without_cloud_or_retry`：`--mode refuse --refuse-code cuda_oom` → Refused(cuda_oom) → 安全 failed，detected/expired 空、spawn1/detect1、emits1、transport0；message 与 error.message() 规整一致。
9. `local_detector_startup_refusal_emits_only_a_safe_failed_signal`：`--startup-refuse-code cuda_unavailable` → StartupRefused(cuda_unavailable)，detect_calls==0、worker_ready None、安全 failed、transport0。
10. `detector_failed_only_wakes_an_explicitly_configured_cloud_fallback`：无 fallback 的 refusal 测试外，显式配置的 LLM fallback 仅因 detector.failed 触发 1 次 ScriptedTransport 请求，prompt 只含脱敏失败字段；result listener 不启动（§10.3）。
11. `revoking_run_mid_flight_cancels_ctx_and_kills_the_detector_worker_without_a_signal`：marker 证明 ready/在 detect 内，revoke RUN → cancellation → `DetectorError::Cancelled`、无任何 signal、listener0、ProgramCancelled+RoundAborted、marker PID 消失、撤销→退出 <2s（实测 3.80–29.24 ms，最终验证 11.17 ms，对比 5s fake sleep）、transport0。

### 10.6 实测命令、计数与失败路径证据（本机单次/重跑）

- 命令（worktree 根目录，Windows 11，Rust 1.96.0 debug，Python 3.14.4）：
  `cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_detector_operator -- --test-threads=1 --nocapture`
  实测：**11 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 5.47s–7.98s**（多次重跑；最终验证 7.84s；首轮 10 passed 时 5.69s；新增 helper 单测后 11 passed 的观察为 5.47 / 5.64 / 5.64 / 5.60 / 5.68 / 7.98 / 5.49 / 7.84s，调度波动不是 SLA）。本 target 编译与 clippy 均无本文件 warning（lib/bin 既有 warning 与本 target 无关）。
- `#[ignore]` 测试在默认 cargo test 中报告 ignored（1 个），不访问 GPU/权重。取消测试多次实测 `revoke RUN` 到 stage==3 为 26.7072 / 24.2928 / 8.5786 / 22.3105 / 3.7977 / 29.236 / 11.1736 ms；每次 `pid_alive_after=Some(false)`（OS tasklist 检查）；`change_watch_stats.emits==1` 表明无自动重试。
- 失败路径断言摘要（来自实际运行通过的测试，不是推测）：
  - Host 帧证据过期 / scene stale：`trace.signals == [("detector.result", 0)]`、listener 空、`intent.refused` 恰 1 条且 data 3 键（op=signal、reason=stale_frame_evidence）；`trace.detected.len()==1`（worker 确实算了旧结果/有效结果，Host 拒绝 commit）。scene stale 另断言该源总 refused==1、唯一拒绝 round==切换前旧 round、旧 epoch/旧 frame_seq（见 §10.2）。
  - SIGNAL revoke：`SIGNAL=false`，`RUN/VIEW/CAPTURE=true`，`trace.signals == [("detector.result", 0)]`、listener/failed 空、refused_events 空；detect 正常返回 `Detected`（不是 worker 失败）。
  - 本地 TTL：`trace.detected` 空、`trace.expired.len()==1`（reason=expired_on_delivery、observed>=expires）、`trace.signals == [("detector.failed", 1)]`、failed listener 收到 code=expired/message=expired_on_delivery 且安全 8 键、result listener0、transport 0。
  - Refusal/startup refusal：`trace.errors.len()==1`、相应 typed code、result listener0、failed listener1、安全 8 键、transport0、失败一次后无重试（spawns/detect_calls/emits 断言）。
- 这些断言只证明当前 fake/Host 合约路径；不代表真实模型精度、吞吐或生产 SLA。

### 10.7 可选真实 GPU operator happy path（`#[ignore]`，实际多次单例试跑）

- 需 `HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1` 且 `HR_LOCAL_DETECTOR_WEIGHTS` 指向外部 cache 的 pinned checkpoint（本机 `<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth`，14,069,355 B，仅以环境变量传入；未复制/提交路径或权重到仓库）。无 env 时显式失败。
- 命令：`cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_detector_operator -- --ignored --test-threads=1 --nocapture`；实测：首次运行（当时默认套件 10 测）**1 passed; 0 failed; 10 filtered out; finished in 14.23s**；加入 helper 单测后重跑 **1 passed; 0 failed; 11 filtered out; finished in 12.99s**；rustfmt 后最终重跑 **1 passed; 0 failed; 11 filtered out; finished in 7.07s**（debug，RTX 4060 Laptop 8GB，Windows 11，Python 3.14.4；时间包含真实 Python/torch/SSDLite 启动与 warmup，波动大，单次观察不是 SLA）。
- 测试：Pillow 的 `tools/local_detector/make_fixture.py` 仅在系统临时目录渲染程序化 640×480 卡通图，读取 `synthetic_detector_scene.rgba8` 到内存后立刻删目录；未截屏、未提交图/权重。Host `RecordingDevice` 脚本 baseline（4）+ fixture（120）原始帧，场景 viewport 640×480；真实 `tools/local_detector/detector_worker.py` 由 `DetectorWorker::spawn` 启 `--vram-budget-mib 512`、`timeouts 180s/60s`、示例 TTL 120s，走完整 `FrameChange`→Host Program→`ctx.change_frame`→RealWorker.detect→`ctx.signal("detector.result")`→Signal listener。
- 实测 summary：首次运行 `generation=5`（change frame_seq）、`objects=2`、labels `["clock","cell phone"]`、`latency_ms=59.564`、memory peak allocated 32.09 MiB、`stage_elapsed_ms=13828.5`；rustfmt 后最终重跑同为 `generation=5`/`objects=2`/labels `["clock","cell phone"]`，`latency_ms=52.729`、memory peak allocated 32.09 MiB、`stage_elapsed_ms=6759.7`。断言 ready engine/device cuda:0/model_sha256/classes 80/cpu_fallback false/budget 512、`completed_at_ms < expires_at_ms`、bbox 在 640×480 内/confidence 非递增/包含 cell phone、payload 精确脱敏键集与 listener 1 次、sender==source、failed listener 空、transport0、device acts 空。卡通图把篮球/手机类物体判成 `clock`/`cell phone` 只是管线 smoke，**不声称 UI 精度、真实截图召回、吞吐或延迟保证**。
- **真实 GPU 负路径未跑**：GPU 上的 TTL expiry、worker expired、refusal/startup refusal、SIGNAL/RUN revoke、上层取消、timeout、flood、异常响应/poison、VRAM 拒绝均未在真实 GPU 重跑；它们只由默认 fake/Host operator 测试（§10.5）与既有 `local_detector_bridge` fake 测试覆盖。GPU 只证明 1 次成功路径的 Host→operator→listener；未证明长稳、显存不漂移、热节流、多 worker/并发/其它 GPU/OCR-ASR 共驻。

### 10.8 仍未做、限制与 OCR 测试模式的关系

- **仍未做生产化**：没有生产 operator 注册（`ProgramRegistry` 只在测试内构造）、没有默认启用的 Trigger/配置/CLI/开关、没有 `kernel/src` 生产变更、没有生产 `detector.result`/`detector.failed` 消费者、没有默认云回退或真实云调用；只在 `kernel/tests/local_detector_operator.rs` 中保留可运行示例与证据。真实 GPU 仅成功 1 例；负路径、稳定性和吞吐未验证。
- **消费者侧护栏未做**：测试 listener 只记录 `ctx.sender()`/`ctx.args()`，不校验 payload.generation 是否等于当前 scene generation、不校验 expires_at_ms 是否仍然有效，也不据此驱动设备动作；生产消费者必须自行做 generation/expiry/场景判断。Host commit gate 是本测试的权威证据，不是消费者长期使用保证。
- **本地 TTL 与 Host 时钟**：本地 TTL 是墙钟半开门，系统时钟回跳会延长窗口；Host `ManualClock` ages/generation 独立。测试没有模拟时钟回跳或跨 round 场景复用。
- **不夸大精度/性能**：fake 的 5 个对象是固定 fixture；真 GPU 只 1 个程序化卡通场景，labels clock/cell phone，不是真实 UI 精度、召回率、延迟或吞吐证明；未做真实用户截图/私有数据读取，未提交任何图/权重。
- **与 OCR 测试模式**：本测试采用与 `local-vision` worktree 的 `kernel/tests/local_ocr_operator.rs` 相同的公开 Host 测试模式（in-process `Body::Thread` Program、`ctx.change_frame()`、`ctx.cancellation()`、RecordingDevice 脚本帧、ManualClock、ScriptedTransport、listener Signal Trigger、revoke/expiry 检查），但 **detector 业务名/协议/types/signal 名/对象形状/失败 payload/断言数据均为独立 detector 实现**，未复制 OCR 文案与声明，未修改 OCR 工作树或源码；OCR 的 v1 测试仍是独立参考，本 test target 不依赖 OCR 文件。
- **可回滚性**：第三阶段只新增一个测试 target、依赖现有公开 API 和 fake 默认关闭钩子、更新本文档；可单独 revert 本 commit，不影响第一/第二阶段或其它 worktree。
