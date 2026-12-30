# 本地目标检测（第一阶段）：CUDA-only SSDLite320 Python JSONL worker

**Status: additive phase-1 prototype. Python worker + deterministic fake + tests + optional real-GPU evidence + manifest/NOTICE. 未接 Host / Trigger / ProgramCtx / Rust 桥，未修改任何 OCR 代码或其它已有文件；未 push、未开 PR。**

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
| [evidence/gpu-selftest-2026-12-30.json](../tools/local_detector/evidence/gpu-selftest-2026-12-30.json) | `--self-test --runs 6` 的脱敏实测 JSON（进程内协议处理路径）。 |
| [evidence/gpu-protocol-smoke-2026-12-30.json](../tools/local_detector/evidence/gpu-protocol-smoke-2026-12-30.json) | 真实子进程 JSONL 协议 + 8 个拒绝探针的脱敏实测 JSON。 |

### 明确不做（本阶段）

不做截图/编码采集、不做 Host 信号/授权、不写 `detector.result` 信号、不做 Rust 桥/取消 kill/reap/超时、不做 env 白名单（当前测试 harness 继承环境；未来桥接层必须按 `LOCAL-OCR.md` 的 allowlist 策略收窄）、不做 TTL 调度/常驻池/并发/批处理、不做第二模型（FRCNN 留作记录在案的备选）、不做 ONNX/CV2/Ultralytics/YOLO/AGPL、不做云端回退、不做 CPU 推理分支、不做框到点击坐标/DPI/窗口映射。唯一写入仓库的是新增的 `tools/local_detector/**` 与 `docs/LOCAL-DETECTOR.md`。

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
- `objects`：按 `confidence` 严格降序（同分按原始候选索引稳定打破），最多 `max_objects` 条；低阈值被过滤；`confidence >= min_confidence` 才保留（阈值是闭区间，0.0 也合法）。`confidence` 有限且 [0,1]，输出四舍五入 4 位小数；`bbox` 是 **`xyxy = [x1,y1,x2,y2]`**，原点在左上，单位是请求原图像素（不是 320×320 内部坐标），满足 `0 <= x1 < x2 <= width` 且 `0 <= y1 < y2 <= height`，四舍五入 2 位小数；允许 ±0.001 px 的浮点过冲夹到边界，真正越界/反序/零面积/四舍五入后坍缩一律拒绝。`label_id` 是上面 91 槽原始槽号；`label` 是该槽名。对象只含这四个键。
- **过滤与拒绝的区别**：原始模型 300 条候选中，槽 0（`__background__`）与 10 个 `N/A` 占位槽直接丢弃（不输出、不报错）；有效类但低分被阈值丢弃；最终最多 `max_objects` 条。任何非占位候选若 `label_id` 越界/非整数、`confidence` NaN/Inf/越界、`bbox` 非有限/反序/零面积/越界，整个请求 typed refused `invalid_engine_output`（无 `objects`）。未知标签名不会从 worker 发出；未来 Rust 桥仍须对 `__background__`/`N/A`/大小写绕路等 poison 再校验。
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

顶层错误 code 为 `invalid_json`、`invalid_request`、`line_too_large`。无 `request_id`/`objects`/`completed_at_ms`，进程继续读下一行。`shutdown` 优雅退出 0，后续行不再处理；EOF 也退出 0。同一进程可顺序服务任意多个 `detect`（单在途；协议不提供并发/取消；取消、timeout、kill、reap 属于下一步 Rust 传输层）。意外异常在服务和启动边界被捕获并转成 typed JSON，不打印 traceback；stdout 坏/断开时仅静默非零退出。

## 4. 确定性测试替身（fake）与默认测试

`python tools/local_detector/fake_detector_worker.py --weights <ignored> --vram-budget-mib 512 --min-confidence 0.30 --max-objects 32 --max-frame-bytes 25165824`

fake 只导入 stdlib 与共享 `detector_protocol`；不导入 torch/Pillow，不读 `--weights`（接受但忽略，便于与真 worker 同启动参数），不碰 GPU/文件/网络。它的 ready 是合法 schema 的固定 fixture（`engine_version:"fixture-fake"` 等）；`objects` 是固定候选，不是模型输出，不得用于任何精度/延迟/显存结论。默认阈值 0.30 下假对象为 `cell phone 0.91, laptop 0.74, person 0.61, cup 0.42, book 0.33`（`toothbrush 0.17` 被过滤），并随 `--min-confidence`/`--max-objects` 过滤/截断；空结果仍是 `status:ok, objects:[]`。

测试钩子（默认关闭；详细列表见 fake 文件头）：

- `--mode ok|refuse|hang|no-read`、`--delay-ms`、`--refuse-code`、`--expire-after-inference`（确定性返回 after-inference expired，`observed_at_ms=max(now,expires)`，无 objects）、`--startup-refuse-code/--startup-exit-code`。
- `--anomaly KIND` + `--anomaly-after N`：篡改结果，供未来 Rust 响应校验用。含 `invalid_json`、`unknown_status`、`wrong_request_id/generation/expires`、`wrong_dimensions`、`missing_objects/width/echo`、`wrong_type`、`extra_top_level`、`bad_confidence/negative_confidence/nan_confidence/inf_confidence`、`bbox_reversed/out_of_bounds/zero_area/wrong_length`、`unknown_label/placeholder_label/label_id_mismatch/case_label/object_extra_field`、`too_many_objects`、`crash`。
- `--bad-ready KIND`：篡改 ready（protocol、engine、engine_version、torch、cuda、device、device_name、budget、network、missing-vram、wrong-sha、weights-bytes、classes-count、max-objects、min-confidence、max-frame-bytes、missing-field、cpu-fallback）。
- `--start-marker PATH`（在延迟/挂起前原子写 pid/request/generation/expiry）、`--lifecycle-log PATH`（append-only ready/detect 事件）、`--dump-env PATH`（写环境变量名排序列表）、`--oversize-bytes N`（写一个未终止超长行后 sleep）——后两项及 `--mode no-read`/`--oversize-bytes` 的钩子本身未在默认套件中单独实跑，留给下一步传输层测试。

### 4.1 确定性命令与实测结果

在干净 worktree 根目录：

```powershell
python -m unittest discover -s tools/local_detector -p "test_*.py" -v
```

实测：**`Ran 71 tests in 8.043s` / `OK (skipped=6)`，exit 0**。执行通过 65 个 = 纯 stdlib 64 个（core 42 + fake 22）+ Pillow 场景重建 1 个；跳过 6 个真实 GPU 测试（显式 skip 原因给出所需环境变量）。不需要权重、GPU、torch 或网络即可跑绿；Pillow 是该场景重建测试的可选依赖，没有 Pillow 时该 1 项也 skip 并标明。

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

- ready + 过期 + 6 请求 + shutdown 全在**同一个 child 子进程**内顺序完成；collector 观测 `spawn_wall_ms=5966.16`（Popen→ready），ready `load_ms=248.09`、`warmup.ms=469.548`、budget 512、allocated 13.34 / reserved 80.0 / peak 42.76 MiB、free before 7106.0 / after 7008.0 / total 8187.5。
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
- **模型不是沙箱**：worker 与用户同权限，继承调用环境（除非未来 Rust 父进程收窄）；同用户可读文件、已安装 site-packages 和传入的 `--weights` 都是可信配置。只运行审阅过的 worker，不能当作运行不可信代码的隔离层。未来桥接层应按 `#256` / `LOCAL-OCR.md` 的 env allowlist（`SYSTEMROOT/PATH/TEMP/TORCH_HOME/CUDA_*` 等；不含 `PYTHONPATH/PYTHONSTARTUP`/API key canary）启动子进程，并实现总 deadline、取消、kill/reap；当前 harness 未做 env scrub，也未测取消/超时。
- worker 的 `generation`/`expires_at_ms` 只是回显 token 与本地过期门；**不是授权或新鲜度权威**。未来 Host/ProgramCtx 需独立检查帧证据 age、scene generation、live permission、取消与 SIGNAL 消费方自身的 generation/expiry；未做跨进程/跨 round 绑定或单调消费者护栏。
- 不自动云端回退；没有云请求/付费 API。worker 本地失败只返回 typed 拒绝，不发送图像或框给任何远端。
- **非 UI 精度**：COCO 80 类对网页控件、小图标、中文、图表、遮挡/暗色 UI 的召回未知；本合成卡通图已把篮球误分成 `clock`、没有可靠识别苹果；`cell phone` 只是在该程序化图上的管线 smoke。不能以“没检出”证明不存在对象，也不能把 bbox 当屏幕坐标/DPI 映射或据此执行破坏性/高权限动作；第一版只是本地观察，不是 OCR 替代品或通用 UI 理解。

## 7. 已知限制与未测边界

- **未接产品**：没有 `local_detector.rs`/Rust transport、没有 `detector.result`/`detector.failed` 信号、没有真实 Host/ProgramCtx/Trigger/RecordingDevice 测试；未改 `lib.rs` 或任何 OCR、ROADMAP、文档。衔接下一步应在 `#256` transport 决策后抽取共享传输并做薄 Rust 桥（单测对象 schema poison、env canary、deadline/cancel kill/reap、真实 Host 场景），不在本阶段复制 OCR 的 1,000+ 行桥接代码。
- **未做取消/超时/重启**：worker 单在途且只按 stdin 顺序服务；无内部请求超时、无取消令牌、无 kill/reap、无 worker 池/空闲 TTL/预热复用/并发/批处理/自动重试。当前若每次 Program round 冷 spawn，需注意 Python/torch 导入数秒级冷启动会占掉短 TTL；实测 collector 一次 spawn→ready 5.1 s，开发期首次冷跑外层墙钟波动到 ~47 s，热请求仅几十 ms；不是 SLA。
- **真实 GPU 覆盖范围**：仅一台 RTX 4060 Laptop 8GB、Windows 11、上述精确 torch/torchvision 构建、一个 worker、一个顺序调用者；只跑了 6 次短序列 + 自测，未证明长稳/显存不漂移/热节流/多 worker/并发/其它 GPU，也未测 OCR/ASR 共驻。
- **真实 GPU 未直接触发**：`expired_after_inference`（只通过 mock 时钟单元测试丢弃 objects 与 fake `--expire-after-inference` 钩子验证；真实计时不稳定，不硬造）；`invalid_engine_output` 的实际 GPU 触发（纯归一化单测覆盖所有 poison；fake 钩子覆盖响应侧）；`vram_budget_exceeded` post-check exit 5 的真实触发（4/8/16 MiB 实测走 `cuda_oom` exit 6；未对 budget 边界系统扫描）；state_dict 校验通过后文件内容损坏（SHA 不符会先被拒绝，未构造同 SHA 的坏 state_dict）；推理中 OOM（collector 只有启动/搬设备 OOM）；非默认 `--min-confidence`/`--max-objects` 的真 GPU 组合（mock/fake 与归一化单测覆盖）；取消/超时（未实现）。
- **只支持范围**：仅 SSDLite320 MobileNetV3-Large COCO_V1；不选 FasterRCNN/ONNX/OpenCV DNN/其它模型；只接受 `rgba8` 紧致帧（alpha 丢弃），不接受 RGB/编码图/截图文件；默认 `max_frame_bytes` 24 MiB 意味着即使尺寸 ≤4096，超大帧（如 4096×4096 RGBA=64 MiB）需显式调大上限到 ≤67,108,864，且大帧未做真 GPU 性能测试。
- **平台/依赖**：只在 Windows x86_64 实测；Linux/macOS 未测。场景重建的精确哈希只在 Pillow 12.2.0 固定；其它 Pillow 版本测试只验证确定性与尺寸。fake 是纯 stdlib，但真实 worker 依赖环境里的 Python 3.14.4 + torch/torchvision/Pillow/NVIDIA CUDA；没有新增硬依赖。
- **fake 钩子未全测**：`--dump-env`、`--mode no-read`、`--oversize-bytes` 为下一步桥接测试保留，本轮未单独实跑；其余启动/echo/对象 poison/bad-ready/hang/生命周期钩子均有黑盒测试。
- **离线不是 OS 隔离**：权重路径/哈希检查与阻断 loader 的测试证明实现未触网；未做防火墙/断网系统级证明；torch/torchvision 其它间接网络行为未审计。
- **时钟**：expiry 用墙钟 epoch ms，系统时钟回跳会延长窗口；Host 的证据 deadline 才是最终权威（未来接入时）。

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
```

本次实测：默认 `Ran 71 tests in 8.043s, OK (skipped=6)`；opt-in GPU `Ran 71 tests in 56.753s, OK`；自测 6/6、协议 6/6、8 拒绝探针全 typed。以上数字均为单次本机观察，不是 SLA/吞吐/精度/共驻证明。

**下一步**：等 lead/#256 确定共享传输方案后，才新增薄 Rust `local_detector` 桥（复用共享 JSONL transport、env 白名单、严格 response/对象 schema 校验、deadline/取消 kill/reap、真实 Host/ProgramCtx 场景）及 `detector.result` 信号；本轮刻意不复制 OCR 桥，也不把 Python-only CLI 冒充最终原型。回滚：本分支是纯新增，`git revert` 该提交即移除 `tools/local_detector/**` 与 `docs/LOCAL-DETECTOR.md`，不影响已有文件/PR/worktree。
