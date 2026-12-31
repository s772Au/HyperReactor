# 持续追踪（`tracking::continuous`）

本文说明持续追踪的状态机、身份规则、轨迹与速度估计、遮挡窗口和可插拔接口。实现位于 `kernel/src/tracking.rs` 的 `continuous` 模块，测试位于 `kernel/tests/tracking_continuous.rs`。

## 1. 入口与兼容

- 既有两帧比较式 `tracking::Tracker` 的 API 与行为不变，原有测试的断言不变。
- 新能力只在新入口 `tracking::continuous::ContinuousTracker` 上提供。它与 `Tracker` 共用 `State`、`TrackRef`、提交路径 `Click` 和 `Kernel::program_track_click`，因此设备侧的复查、时效和权限判定完全相同。
- `TrackRef` 增加两个只读入口：`identity()` 返回该引用绑定的可信标识（没有标识源时为 `None`），`position(now)` 返回最近一次确认的实测中心点。两者都不改变提交路径。
- `vision::Detection` 增加 `Detection::mint(frame, bounds)`：受审查的检测代码只能把候选框绑定到真实帧，池、帧号和采集时间不能由调用方提供。

## 2. 状态机

| 状态 | 含义 | 允许动作 |
|---|---|---|
| `Visible` | 最近一次观察已确认身份和位置 | 可绑定点击 |
| `Occluded` | 目标暂时不可见，或证据不足（离群观测待确认、预测器否决） | 暂停 |
| `Ambiguous` | 多个候选可能符合原身份 | 终态，需重新选择 |
| `Lost` | 超时或连续性破坏（帧池变化、时间倒退、标识不符、标识暂缺、无标识重获） | 终态，需重新选择 |

转移：

- `Visible → Visible`：唯一候选通过身份、可达范围、运动门和预测器检查。
- `Visible → Occluded`：可达范围内没有候选；或候选偏离轨迹预测超过 `outlier_px`（记为待确认）；或预测器否决。
- `Visible → Ambiguous`：可达范围内有多个候选；或上一确认帧的其他同款目标也能到达该候选；或同一可信标识出现在多个候选上。
- `Visible → Lost`：帧池变化、采集时间倒退、距上次确认超过 `max_gap_us`、候选超过 64 个、检测失败、标识不符或暂缺、候选超出物理可达范围。
- `Occluded → Visible`：窗口内凭可信标识重新出现；或待确认的离群观测被下一次观察证实（机动）；或下一次观察回到轨迹预测上（离群是噪声）。
- `Occluded → Lost`：窗口超时；标识不符或暂缺；没有可信标识时目标重新出现；页面或应用实例换命名空间。
- `Occluded → Ambiguous`：待确认的离群观测有多个候选，或其他同款目标也能到达；没有可信标识时重新出现的有多个同款候选，或无法与其他同款目标区分。

`Ambiguous` 与 `Lost` 是终态，之后的 `observe` 直接返回当前状态。同源旧帧（帧号不大于已见帧号）被忽略，不回退状态。

每次离开连续可见区间（进入非 `Visible`，或帧号不连续）都会使连续区间编号加一，此前排队的动作永久失效，即使同一标识后来恢复也要重新请求。

## 3. 每帧处理顺序

`observe(frame)` 按固定顺序处理，前一步命中即结束：

1. 终态：直接返回。
2. 帧池与上次确认的帧池不同：`Lost`。
3. 帧号不大于已见帧号：忽略。
4. 采集时间早于已见帧：`Lost`。
5. 距上次确认超过 `max_gap_us`：`Lost`（遮挡窗口与确认间隔共用这一上限）。
6. 检测器返回 `None`、候选超过 `MAX_CANDIDATES`（64）、候选不属于本帧或落在授权区域之外：`Lost`。
7. 关联（见第 4、5 节）。

## 4. 身份规则

### 4.1 只有画面

- 可达范围：以上次确认中心为原点，按每轴最大速度 `speed_px_s` 和实际时间差得到半径（切比雪夫距离，向上取整）。这是物理上界，任何接口都不能放宽。
- 唯一性：可达范围内必须恰有一个候选，并且上次确认帧里的其他同款目标都无法到达它。
- 运动门：轨迹已有速度时，候选与预测中心的偏差不得超过 `outlier_px`。
- 目标消失后再次出现时不能用画面重新绑定引用：只有一个候选时进入 `Lost`；有多个同款候选或无法区分时进入 `Ambiguous`。外观一致不是身份证据。
- 跳帧时可达范围放宽（见 5.4），身份要求（唯一性）不放宽。

### 4.2 有可信标识

- 宿主通过 `IdentitySource` 按同一画面为每个候选框提供 `Identity { namespace, object, generation }`。每帧每个候选只查询一次。
- 只接受标识三元组完全相等的唯一候选；同一标识出现在多个候选上进入 `Ambiguous`。
- 候选仍须在物理可达范围内，超出即 `Lost`。
- 没有任何候选带绑定标识时：
  - 存在命名空间不同的标识：页面或应用实例已变化，`Lost`。
  - 可达范围内有其他候选（标识不符或标识暂缺）：`Lost`，不退回纯视觉规则。
  - 可达范围内没有候选：`Occluded`，等待窗口内的重获。
- 跟踪器自己生成的轨迹编号、模型给出的名字、外观相似度都不能充当这个标识；接口上只有 `IdentitySource` 一种来源。

### 4.3 标识同步

- `TrackRef` 在选择时绑定标识，之后不变。`TrackRef::identity()` 与 `ContinuousTracker::identity()` 返回同一个值。
- 对象号复用必须由宿主换代：换代后的三元组与绑定标识不等，跟踪器拒绝继续，`Lost`。旧引用不会指向新对象；新对象需要重新选择并得到新引用。
- 页面或应用实例变化必须由宿主换命名空间：跟踪器发现不同命名空间即 `Lost`，不等待窗口。
- 同一三元组再次出现但连续性证据不成立（超出物理可达范围、超出遮挡窗口、帧池变化、时间倒退）时同样拒绝。**已知限制**：三元组相同且连续性成立时，跟踪器无法分辨未换代的对象号复用，只能依赖宿主履行换代义务。

### 4.4 交叉

- 两个同款目标交叉移动时，身份靠可达范围加唯一性保持：候选在可达范围内，且其他同款目标到不了它。轨迹预测只用来否决不一致的候选，不用来在多个候选中挑选。
- 完全不可区分的交换（两个候选都在可达范围内，或其他同款目标也能到达）进入 `Ambiguous`，不会悄悄换目标。仅凭画面无法区分“穿过彼此”和“碰撞后折返”。
- 有可信标识时，交叉由标识决定：每个跟踪器只接受带自己标识的候选，仍须满足可达范围、运动门和预测器检查。

### 4.5 遮挡与重获

- `Visible → Occluded → Visible`：目标消失后，在 `max_gap_us` 内（自上次确认起算）凭同一可信标识重新出现并通过可达范围与预测器检查。
- 超时：`Lost`。
- 标识不符或暂缺：`Lost`。
- 没有可信标识时，即使外观一致且位置符合预测：`Lost`。

## 5. 轨迹与速度估计

### 5.1 环形轨迹

- 保存最近 `trajectory_len`（2 到 64）次确认的位置与时间 `Fix { center, captured_us }`，最旧的被挤出。待确认的离群观测不进入轨迹。
- 只有确认过的实测位置进入轨迹；预测值从不进入轨迹。

### 5.2 速度

- 对轨迹内全部点按时间做最小二乘直线拟合（每轴一条），斜率即速度，单位 px/µs，以 `i128` 分数保存。`velocity_px_s()` 返回四舍五入到 px/s 的结果。
- 只有一个确认点，或所有点时间相同：没有速度估计，此时不做运动门检查。
- 预测中心 = 最近确认中心 + 速度 ×（当前采集时间 − 最近确认时间），四舍五入到像素。

### 5.3 离群与待确认

- 候选通过身份与可达范围检查后，若与预测中心的偏差超过 `outlier_px`，记为待确认（`pending()`），状态 `Occluded`，速度不更新。
- 下一帧：
  - 候选回到预测位置：离群是噪声，按普通观察确认，轨迹继续。
  - 候选在待确认观测的可达范围内且仍不符合旧预测：机动被证实，轨迹以这两个点重建（旧轨迹不再参与速度估计）。
  - 候选再次偏离：替换待确认观测，继续 `Occluded`。
  - 没有候选：放弃待确认；之后只能凭可信标识重获。
- 待确认期间没有可提交的实测位置，预测坐标不会交给设备。

### 5.4 跳帧

- 观察间隔（距上一已见帧）超过 `skip_us` 视为跳帧：可达范围放宽到整个物理可达范围（不再要求候选落在预测的 `outlier_px` 内），身份要求不变，物理上界不变。
- 帧号不连续会使连续区间编号加一，此前排队的动作失效。
- 距上次确认超过 `max_gap_us` 仍是 `Lost`。

## 6. 接口

### 6.1 `ContinuousPolicy`

| 字段 | 含义 |
|---|---|
| `speed_px_s` | 每轴物理速度上界，含测量误差，必须大于 0 |
| `max_gap_us` | 遮挡窗口，也是两次确认之间的最长间隔；必须大于 0 且不超过一小时 |
| `max_age_us` | 点击时效，沿用 `TrackRef` |
| `max_error_px` | 预测器否决阈值（宿主设定） |
| `outlier_px` | 离群阈值：候选与轨迹预测的最大偏差 |
| `skip_us` | 观察间隔超过它视为跳帧；必须小于 `max_gap_us` |
| `trajectory_len` | 轨迹保留的确认点数，2 到 64 |

策略不合法时 `start` 返回 `None`。

### 6.2 `Detector`

```rust
pub trait Detector: Send {
    fn detect(&mut self, frame: &Frame, region: Roi, out: &mut Vec<Detection>) -> Option<()>;
}
```

- 输入：一帧授权画面和固定区域；`out` 进入时为空。
- 输出：`Some(())` 且 `out` 只含本帧实测的候选框（用 `Detection::mint` 生成）；`None` 表示画面源无法读取；`out` 为空表示没有匹配。
- 跟踪器复核每个候选：池、帧号、采集时间必须属于本帧，框必须在区域内，总数不超过 64；否则 `Lost`。
- 内置实现 `IconDetector` 即模板扫描。

### 6.3 `Predictor`

```rust
pub struct Track<'a> { pub fixes: &'a [Fix], pub now_us: u64 }
pub trait Predictor: Send {
    fn predict(&mut self, track: &Track, candidates: &[Detection]) -> Option<(i32, i32)>;
}
```

- 输入：已确认的轨迹（由旧到新，不含待确认观测）、当前帧采集时间、当前候选。
- 输出：预测中心；`None` 表示否决。
- 预测器只能否决已通过全部身份检查的候选：不能挑选其他候选，不能放宽可达范围或身份要求，不能把自己的坐标交给设备。预测值只用于与实测候选比较，偏差超过 `max_error_px` 即否决。
- 内置 `Method::LastPosition` 与 `Method::ConstantVelocity`（用轨迹拟合速度）实现了该接口。

### 6.4 访问器

`reference()`、`state()`、`identity()`、`position()`、`velocity_px_s()`、`trajectory()`、`pending()`。

### 6.5 给程序读取的短时运动预判

用 `Tracker::motion_sensor()` 或 `ContinuousTracker::motion_sensor()` 为每个消费者单独创建读取器。每帧确认后调用 `forecast(now_us, target_us)`，两个绝对时刻沿用帧的微秒时钟。示例中第 2 帧预测 10 毫秒后中心在 x=30，第 3 帧实测 x=29，残差为 −1 像素，下一次预测随之修正。预测坐标只供观察。身份判定、设备提交和证据时效仍然使用实测帧。

- 默认模式以最新实测位置为起点。同向时将旧速度与两帧速度取平均，停止或反向时直接采用新速度。检测框抖动明显时可创建 `tracker.motion_sensor().smoothed()`，按新实测与上次推算之差修正位置（3/4）和速度（1/4 除以采样间隔）。平滑可能延迟转向响应。
- 至少需要同一段可见轨迹的连续两帧，采集时刻严格递增。同帧重复查询不重复更新。跳帧、遮挡、待确认、算法失效、读取过期等情况没有可用预判。中断后要重新积累，持续追踪还检查 `skip_us`。
- 目标时刻必须晚于当前时刻。从最近采集算起的总提前量不得超过最近采样间隔的三倍、`max_gap_us` 和 `max_age_us` 中的最小值。按轴限制速度和相对实测中心的最大位移，预测中心出界时返回 `None`。测量值、预判和残差使用图像像素，速度用像素每秒。

使用 `tools.vision.tracks` 的宿主可以直接读取已绑定的轨迹。以下示例假设配置名为 `go`，在首次绑定后创建读取器，保存在消费方。令 `now_us` 与宿主时钟同源，每次发布后读取一次。

```rust
let mut motion = host.vision_motion_sensor("go", None)?;
// 后续每帧沿用同一个 motion，首帧建立基线。
if let Some(fix) = motion.forecast(&host, now_us.saturating_add(10_000)) {
    println!("measured {:?}, estimated {:?}", fix.measured, fix.predicted);
}
```

`None` 选择当前主绑定。`Some(&algorithm_id)` 只读已存在的同名、同版本算法变体。读取器不会新建变体、请求截图、调用模型或发出设备动作。返回位置均为视口 CSS 像素，即使 DPR 为 2 也不放大坐标。可以在创建时调用 `.smoothed()`，各个消费者独立积累样本。

如果消费者刚订阅或漏读了发布，可以调用 `motion.forecast_latest_pair(&host, target_us)`。它用跟踪器最近两次连续且仍在有效期内的实测中心计算速度。例如，目标依次出现在 x=100、108、104，漏读中间一帧的消费者仍能从 108 到 104 看出目标已向左移动。直接持有 `Tracker` 的程序也可以调用 `tracker.forecast_latest_pair(now_us, target_us)`。这次查询不读取或更新平滑历史，`residual_px` 为空。若跟踪器自身漏帧或目标曾被遮挡，需要等它重新确认连续两帧。

每次读取都核对原绑定、采集者版本、场景、最新帧和当前候选的身份与实测中心。锁被占用、观察过期或证据不一致时返回 `None`。场景切换、撤销算法或同名重绑后，等新绑定可用再创建读取器。若仅因首帧预热而返回 `None`，要保留读取器才能积累第二个样本。可用 `cargo test --locked --manifest-path kernel/Cargo.toml --test tracking_algorithms vision_motion` 复现移动、反向修正和失效测试。

在仓库根目录运行 [motion_sensor](../kernel/examples/motion_sensor/main.rs)。程序从 `latest_frame()` 读取受限的合成画面，跟踪预选标记，把预判通过 `motion` 信号交给另一个 Trigger。四帧里首帧预热、两帧产生消息、最后一帧已撤销 VIEW。示例核对发送者、程序完成和轮次回执，全程无设备动作。它只接受固定场景、几何和连续帧号，切换来源需要重新选择目标。

媒体时间线的已解码 `StoredFrame` 使用 RGBA，跟踪池和 `Icon::bgra` 使用 BGRA。`FramePool::try_publish_rgba` 在写入空闲槽时交换红蓝通道，保留透明度和原始采集时刻。它要求区域原点、尺寸和像素长度都吻合，拒绝编码帧。返回的序号只属于本地池。调用方仍要先按源帧检查场景、序号和时效，避免漏帧被本地连续编号掩盖。

```sh
cargo run --locked --manifest-path kernel/Cargo.toml --example motion_sensor
cargo run --locked --manifest-path kernel/Cargo.toml --release --no-default-features --example motion_sensor -- --timing
```

每种合成轨迹共 23 次单步预判，先预测再与下一帧的无噪声位置比较。输出数组依次为保持原位、相邻两帧匀速外推、默认预判和平滑预判。

| 水平累计绝对误差（像素） | 保持 | 两帧 | 默认 | 平滑 |
| --- | ---: | ---: | ---: | ---: |
| 匀速 | 46 | 0 | 0 | 0 |
| 匀速加抖动 | 46 | 36 | 27 | 12 |
| 反向 | 69 | 6 | 6 | 24 |
| 停下 | 27 | 3 | 3 | 12 |
| 加速 | 59 | 9 | 7 | 12 |

反向时三个预判器的最大单步误差都达到 6 像素，保持原位为 3。可选计时轮换运行仅跟踪、加默认读取器和加平滑读取器三组，预热 10 批后统计 200 批，每批 128 帧。p50/p95 是批内每帧平均耗时的分位数，涵盖 112×16 像素的内存复制、检测、跟踪和选定读取器，排除了屏幕采集、Trigger 调度及信号传输。

### 用下一帧的小块图像检验预判

在仓库根目录运行以下命令，比较两种选区方法交给下游 Trigger 的实际像素。

```sh
cargo run --locked --manifest-path kernel/Cargo.toml --no-default-features --example motion_sensor -- --follow
cargo test --locked --manifest-path kernel/Cargo.toml --no-default-features --example motion_sensor
```

两次回放使用相同的 12 帧合成画面。跟踪程序先用上一帧留下的实测中心或预判中心确定 3×3 窗口，在下一帧用 `pin_frame` 取得该区域，再通过 `call_with_frame` 交给检测程序。检测程序没有 `VIEW`，只能在本次调用中用 `received_frame` 读取这九个像素。它核对发送者，检查标记颜色，回传帧号与是否命中。跟踪程序收到答复后才用当前完整画面更新下一次预判。两组均需读取完整画面来跟踪，只有下游的图像输入受限。

| 输出字段 | 这条轨迹上的帧号 |
| --- | --- |
| `frames`（两组实际检测） | 3、4、5、6、7、8、9、11 |
| `held_hits`（沿用上次实测位置） | 5 |
| `forecast_hits`（使用一步预判） | 3、4、7、9 |

第 5 帧目标突然停下，原位置命中，预判越过目标。第 8 帧反向，两组都漏检。示例要求帧号连续且采集时刻恰好等于预定时刻，第 10 帧晚了 1 微秒，直接放弃。第 11 帧目标消失，两组收到的都是背景，也就没有留给第 12 帧的新预判。测试另在第 3 帧前撤销跟踪程序的 `VIEW`，确认已有预判不能触发裁片传递。程序检查每次调用和轮次回执，全程无设备动作。此处只比较固定轨迹的命中情况，未测量整机提速。

### 采样间隔变化时如何选区

当帧间隔不固定时，处理时刻可能比采集时刻晚几毫秒。下面的对照把这两个时刻分开。

```sh
cargo run --locked --manifest-path kernel/Cargo.toml --no-default-features --example motion_sensor -- --jitter
```

每次确认目标后先调用 `MotionSensor::forecast`，记录下一帧的名义预判。下一帧到达、跟踪器还没有观察它时，调用 `forecast_for_capture(now_us, sequence, captured_us)`。它使用上次保存的位置和速度，按实际采集时刻计算中心。调用不会读取新像素或更新滤波器。随后用正常的帧授权和固定快照接口提取裁片，核对场景、图像 ID、帧号、采集时间和区域。评分完成后才用完整画面修正跟踪结果。

采集时间必须晚于上次预判，且不晚于处理时刻。帧号必须恰好加一。处理时原观测仍需可见、有效且未被替换，预测范围仍受时间、速度和观察区域限制。连续跟踪还会检查 `skip_us`。调用方负责核对帧来源，切换场景或重绑目标时应重新建立传感器。预判不能代替 `VIEW`、目标确认或提交证据。

这条合成轨迹有 10 帧。第 3、6 帧与前帧相隔 20 毫秒，第 8 帧的间隔是 10 毫秒加 1 微秒，其余间隔为 10 毫秒。处理延迟为 0 到 6 毫秒。三组对第 3 至第 9 帧各检查一次，各给下游 9 个像素。第 9 帧目标消失，第 10 帧没有可用预判。

| 选区中心 | 命中帧号 |
| --- | --- |
| 上次实测位置 | 4 |
| 固定向前推算 10 毫秒 | 7、8 |
| 按采集时刻推算 | 3、6、7、8 |

例如，第 3 帧的实测横坐标是 33。上次位置是 27，固定预判为 30，按采集时刻推算为 33。若把 6 毫秒处理延迟也算进去，会预测到 35，标记就落在裁片外。第 4 帧突然停下，只有沿用上次位置能命中。

## 7. 设备提交

`Kernel::program_track_click` 对持续追踪的引用走同一条路径：绑定时要求 `Visible` 且在 `max_age_us` 内；取得设备资源后解析当前实测坐标；提交时再次核对连续区间编号、状态、最新帧池、帧号、采集时间、原框像素和截止时间。非 `Visible`、待确认、过期或复查失败时动作被放弃。

## 8. 与两帧比较式 `Tracker` 的差别

| 情形 | `Tracker` | `ContinuousTracker` |
|---|---|---|
| 预测 | 最近两次确认 | 环形轨迹的最小二乘拟合 |
| 离群观测 | 超出 `max_error_px` 即 `Occluded` | 记为待确认，不更新速度，可被证实或丢弃 |
| 纯画面遮挡后重现 | `Ambiguous` | `Lost` |
| 纯画面跳帧 | `Ambiguous` | 可达范围放宽，身份要求不变 |
| 标识不符 | `Occluded` | 可达范围内有其他候选或命名空间变化时 `Lost` |
| 标识暂缺 | `Occluded` | `Lost` |

## 9. 已知限制

- 仅凭画面无法严格判断两个同款目标是穿过彼此还是碰撞后折返，也无法识别帧间替换或从区域外突然进入的同款目标。
- 目标在遮挡期间可以改变运动方式，重获不做运动门检查，只检查可达范围和预测器。
- 自定义检测器给出的框在提交时仍要通过图标模板的原框像素复查；框尺寸与模板不一致时动作会被放弃。
- 轨迹算术按 `max_gap_us` 不超过一小时设计。

---

# 可选追踪/预测算法（P04 / G-12）

模型可以通过正式 `track` 工具从宿主已发布且启用的算法清单中选择预测器。只有可信宿主代码能提供 `Predictor` 工厂；JSON 与模型文本只能引用 (name, version) 元数据，不能包含代码、源码或阈值。不可信原生编译隔离未改变；本能力不称为“模型自写 predictor”。实现位于 `kernel/src/host/tracking.rs`、`kernel/src/host/vision_feed.rs`、`kernel/src/host/program/tools.rs`，测试 `kernel/tests/tracking_algorithms.rs`。

## 1. 配置与发布

```json
"tracking": {
  "algorithms": [
    {"name":"last_position", "version":1, "kind":"builtin", "enabled":true},
    {"name":"constant_velocity", "version":1, "kind":"builtin", "enabled":true},
    {"name":"kalman_v1", "version":1, "kind":"trusted_rust", "enabled":true}
  ],
  "default": {"name":"last_position", "version":1}
}
```

- 缺省 `tracking` 仅两内置：`last_position@1` 与 `constant_velocity@1`，均 enabled，默认 `last_position@1`。
- `name` 为安全标识：ASCII 字母/数字/`_`/`-`，首字符字母或 `_`，≤64；大小写敏感。`version` 为正整数，`(name,version)` 唯一。
- `kind` 仅 `builtin` / `trusted_rust`。`builtin` 只允许两内置算法的版本 1；其他名字必须声明为 `trusted_rust`（实际工厂未注册前不可用）。保留内置 id `last_position@1`/`constant_velocity@1` 只能声明为 `builtin`，`trusted_rust` 声明被配置校验拒绝、`register_tracking_algorithm` 返回 `BuiltinConflict`；同名更高版本（如 `last_position@2`）可作为 `trusted_rust` 发布，但旧 `id+method` 仍固定内置 v1。
- `default.name/version` 必须精确指向已声明且 enabled 的条目；未知、重复、禁用默认在 `HostConfig::check`/`resolve` 报配置错。
- `trusted_rust` 条目在 JSON 里只是声明；宿主 Rust 必须调用
  `Host::register_tracking_algorithm(name, version, || Box::new(MyPredictor::new()))`
  绑定可信工厂。JSON 未知字段（含 `source`/`code`/`factory`）被配置形状检查拒绝。注册未在 JSON 声明的 id 会追加为 enabled trusted_rust；已注册重复返回 `AlreadyRegistered`，内置 id 不可替换。
- 运行时管理：`Host::set_tracking_algorithm_enabled(name,version,bool)`、`Host::remove_tracking_algorithm(name,version)`、`Host::tracking_algorithms()`（`TrackAlgorithmDescriptor { name,version,kind,enabled,available }`，不暴露工厂）、`Host::tracking_algorithm_names()`（当前 enabled 且已有工厂的名字）。
- 工厂产品是 `Box<dyn tracking::Predictor>`（两帧 `Tracker` 的 `History` 预测器），在每次需要新绑定时实例化一个；旧绑定不会换预测器。

## 2. 模型选择与动态 schema

`track` 工具参数在兼容旧形状上增加可选 `algorithm`（动态 enum：当前 enabled、已有工厂、且调用者 Trigger 与 track 工具 Trigger 都持 VIEW|HID|RUN 的算法名）与可选 `version`（正整数 pin）：

- 旧 `{"id":n,"method":"last_position"|"constant_velocity"}`：保留；数字引用仍拼 `object:<id>:<method>`，所选算法为该内置版本 1。
- `{"id":n,"algorithm":"<name>","version"?:v}`：数字引用 `object:<id>:<name>`，明确选新算法。
- 候选源命名路径 `{"name":"go"}`：保留，算法用宿主 `tracking.default`。
- `{"name":"go","algorithm":"<name>","version"?:v}`：为配置绑定 `go` 新建所选算法的绑定；`name` 仍是配置绑定名，不是算法名。
- 旧 `name + method` 混用仍 Malformed；`method + algorithm` 混用、`version` 缺少显式 `algorithm` 或旧 `method` 的陪伴、version 0/非整数、未知字段均由 parser 在产生 effect 前拒绝。显式 `algorithm` 的 `version` 可省略（registry 取该 name 当前最高的 enabled 可用版本）或给出精确 pin；显式 version 必须存在且 enabled（大小写错/未声明/伪造版本均为 unknown，禁用为 algorithm_disabled，无工厂为 algorithm_unavailable）。旧数值 `{"id":n,"method":m}`（包括缺省 method 的 `{"id":n}`）在 intents 产生工具负载时固定附带 `algorithm=m.name` 与 `version=1`；注册同名 `trusted_rust` 更高版本不会改变旧 method 调用，仍精确选择内置 `m@1`。旧 `{"id":n,"method":m,"version":v}` 若显式带 v 则按显式 pin 解析（v>1 可命中同名 trusted_rust），新 `algorithm + optional version` 同理。
- 解析/执行拒绝在任何候选或绑定查询、任何设备动作之前：`track_body` 先校验 caller VIEW|HID|RUN、工具 Trigger VIEW|HID|RUN，再解析 live registry，最后才查/建绑定。任何解析/绑定/可见性失败发 `track.algorithm.rejected`（data 含 track/code/reason/caller）；只有 `program_track_click` 真正成功启动跟踪点击流后才发 `track.algorithm.selected`（data 含 track、精确 resolved algorithm {name,version}、requested_version、materialized、caller），工具回执也含 {"track":name,"algorithm":{name,version}}。未启动流（无 view pool/目标不可见/预测器被策略否决等）只有 rejected，不产生虚假 selected。
- 动态 enum 在每轮模型请求装配前（`refresh_round_symbols`）按该轮 caller 权限从 live registry 计算并写入 recipe；正在进行的旧轮保有自己的 catalog 快照。动态 schema 只替换 enum，不是权限授权；真正权限/注册表校验在 track_body 与 TrackRef live 检查。

## 3. 绑定生命周期与隔离

宿主发布每帧时，按命名空间、对象和代次查找候选，在对应位置核对原图标。只有图标匹配且从上次实测位置可达，才更新模板的实测记录。候选列表本身不能推进位置或延长遮挡窗口。默认算法自动重绑同一对象和显式新建绑定都遵守 `speed_px_s` 与 `max_gap_us`。超时后，同一身份需等场景或视图重置、重新采样后才能再次绑定。

切换算法时先检查当前帧是否有实测结果、候选位置、签发权限和时限，再由新算法在这张图上独立核对图标。即使上一算法已经停用，只要新算法可用且证据有效，仍能建立新绑定。实际点击必须经过图像测量和设备预约时的再次核对。

- vision producer 仍主动按 config 绑定每个 `tools.vision.tracks[]` 名字，但只用 `tracking.default` 的有效算法实例化：TrackRef 保存 chosen(name,version) 与工厂对应 live token；`TrackRef::algorithm()` 可读；`vision.track_bound` 事件含 `algorithm:{name,version}` 与 `materialized`。默认算法被禁用/未注册时不回退 last_position，而是跳过绑定并记 reason。
- 显式选择其它算法时，宿主从 vision producer 保存的 host-private 模板（最近授权帧、图标补丁、身份源、中心、固定策略）惰性实例化**新 binding**；`ToolState` 用 (binding name, algorithm name, version) 保存独立 TrackRef，原 primary/其它算法引用不变（“切换仅影响新绑定”）。`{"name":"go","algorithm":"kalman_v1"}` 与 `{"name":"go","algorithm":"constant_velocity"}` 各自有 tracker，可同时存在；再次选择同算法复用它的 live binding。没有模板/未绑定对应算法时明确拒绝（`binding_algorithm_mismatch`/no_track_binding），不静默换 last_position。
- 每个新 tracker 用 `Tracker::start_with_prediction_check`：先要求 Predictor 对初始帧的预测非 None 且与实测中心距离 ≤ 宿主 `max_error_px`；恶意越界预测器在绑定前被否决（`target_not_visible`，零设备动作、无绑定）。持续 observe 仍由原 Tracker 的可达范围/身份/运动门/预测误差检查决定；预测器只能否决已通过身份/物理边界检查的候选，绝不产生提交坐标。实际点击坐标始终是最近确认的实测候选中心（`_recheck` 仍在提交前复核）。
- 宿主策略（`speed_px_s,max_gap_us,max_age_us,max_error_px`，以及 continuous 的 outlier_px 等）只来自 config/tracker，不由算法声明/模型参数覆盖。算法 factory 只返回 Predictor；不能访问候选选择/设备/ROI/阈值。
- 禁用、删除或重新启用同 id 都会使旧 live token 失效：旧 TrackRef 的 `position(now)`/`algorithm_is_live()` 返回不可用，kernel `Click::resolve`/`submit` 在设备提交前 live 检查失败 → 未提交动作零点击；vision producer 把 chosen(name,version) 与 live token 写入 ActiveTrack 自己 `Tracker` 的内部 TrackRef（不是只改发布的克隆）；下一帧 observe 前发现 token 失效只移除该算法 active，并用 revocation-only 清理只删除仍为死 token 的 binding（不清其它算法、不误删刚由更快 disable→re-enable 创建的新 live primary），每个失效 tracker 恰发一次 `vision.track_lost state=AlgorithmRevoked`（data 含 algorithm）。默认算法被重新启用后 producer 用新 live token 主动重绑新 primary（无需新模型调用）；旧已发布引用和旧 active token 永不复活。非默认算法重新启用后旧变体已被清理，仅后续显式选择会惰性创建新的 live 绑定。新调用解析到 disabled/unknown 被拒；旧绑定不会静默复活/换算法。
- 两个 Trigger 使用相同 configured name 的不同算法时各有独立 (name,algorithm) TrackRef/tracker；禁用/撤权某一 Trigger 的 VIEW|HID|RUN 只影响其调用（现有 kernel 权限/代际/暂停检查），不会改写另一 Trigger 的绑定。显式 `algorithm` 省略 version 时 current 是最高 enabled 可用版本，显式 version pin 精确选择；旧数字 `method` 永远固定内置版本 1。

## 4. 未闭边界

- 开放路径只支持可信 Rust 的 Predictor。模型自写/发布可执行原生 predictor 仍需 DR-15 编译隔离设计，未实现也不宣称。
- 注册表产品接入现有两帧 `tracking::Tracker`（`History` Predictor）；`tracking::continuous` 的 `Track`-`Predictor` 及专门策略/检测器发布接口未在本包接入模型选择（仍为 trusted API）。
- JSON 声明 `trusted_rust` 不等于已发布：没有宿主工厂时该算法不可见/不可用；hr-host 正式进程只有编入的宿主注册（当前二进制不动态加载第三方算法）。
- 显式算法的新绑定使用 vision producer 最近授权帧的 host-private 模板；模板过期/目标不可见时拒绝（`stale_view_frame`/`target_not_visible`）。每次选择会新建独立 tracker，数量随选择种类增长；没有 LRU/淘汰策略。
