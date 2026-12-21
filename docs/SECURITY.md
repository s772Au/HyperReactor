# HyperReactor 安全策略引擎

本文说明 `kernel/src/security/` 的威胁模型、每条规则的判定条件、默认策略、外发数据策略，以及引擎不能证明的事项。实现与本文逐条对应；`kernel/tests/security.rs` 核对规则编号、名称与默认开关。

## 1. 位置与职责

引擎是一个同步、纯函数：给定一个即将提交的效果、适配器此刻上报的场景、产生该效果的 Trigger 的能力，以及宿主策略，给出 `Allow`、`Deny { reason, rule }` 或 `Confirm { reason, rule }`。

```rust
pub fn evaluate(
    request: &EffectRequest,
    scene: &SceneState,
    context: &SecurityContext,
    policy: &Policy,
) -> Verdict
```

- 它不读页面、不碰设备、不看时钟、不访问网络、不依赖任何全局状态。
- 它在每个效果真正提交前被调用，结果不缓存（架构约定 I6）。
- 安全靠这里的同步授权与能力边界，不靠提示词，也不靠事后的 Ring 1 检查。

引擎不执行效果，也不实现权限位。权限位是内核已有的 `Rights`；引擎只读取 `SecurityContext.rights`，判断效果所需的能力位是否齐备。

引擎也不接入调度器。宿主在效果真正交给设备适配器之前调用它，位置与内核的提交点复查相同（`dispatch_next` 的提交回调）；每次调用都重新读取场景与能力位。

## 2. 威胁模型

| 威胁 | 例子 | 主要防线 |
|---|---|---|
| 钓鱼链接 | 页面内容诱导模型点进仿冒域名、IP 直连、http 降级、userinfo 伪装 | S01–S08、S30，对场景 URL 和效果目的地都检查 |
| 伪按钮 | 模型看到“播放”，提交时该位置被透明覆盖层占据 | S20–S23，提交点命中测试与元素身份 |
| 导航与重定向 | 脚本跳转、302 链、弹窗之后，模型仍按旧画面操作；适配器没有上报场景 URL | S11–S16、S00 |
| 危险操作 | 支付、转账、删除、发送、授权、下载、文件选择、地址栏 | S24–S27，风险分级 |
| 越权 | Trigger 没有相应能力位，或超出宏声明的效果范围 | S17、S18、S28 |
| 跨轮注入 | 页面文本、工具结果、SQL 结果、宏输出里写着“忽略之前的指令” | `classify_origin`，角色只由来源决定 |
| 敏感数据外泄 | 密码框的值、密钥、令牌、卡号进入日志、归档、模型输入或被填进页面 | `redact`、`redact_value`、`redact_field`、S29 |

信任边界：宿主和适配器上报的 `SceneState`、`SecurityContext` 被视为事实；模型输出、页面内容、工具结果都是不可信数据。引擎能判断的是“给定这些事实，这个效果是否越界”，不能判断事实本身是否为真。

## 3. 判定流程

`findings` 按固定顺序列出所有条件成立的规则，`evaluate` 再套用策略：

1. 场景：URL 是否已知、前台与可见、标题、epoch、revision、对话框、导航、跨源。
2. 场景 URL：协议、userinfo、IP、端口、主机列表、仿冒、格式。
3. Trigger 范围：主机范围。
4. 能力位。
5. 坐标是否在视口内。
6. 目标身份与命中测试。
7. 危险元素：密码框、文件选择、下载。
8. 效果目的地：链接 `href`、表单 `form_action`、地址栏输入、`navigate` 目的地，按 S01–S08 再查一遍。
9. 风险：不可逆、范围上限。
10. 外发文本是否含秘密模式。

第一条处于“拒绝”模式的规则决定结果（同时命中多条时，按上面的顺序报告第一条）；没有任何拒绝时，第一条“确认”生效；都没有则 `Allow`。某条规则被关闭（`off`）时，它不再产生裁决，但 `findings` 仍会列出它供审计。确认绑定只能豁免当前仍处于 `confirm` 模式的规则：处于 `deny` 的规则即使带着一条匹配的旧批准也仍然拒绝，`off` 规则不需要批准。

## 4. 规则表

“默认”一列是规则未在策略里出现时的模式。`off` 关闭，`confirm` 需要人工确认，`deny` 拒绝。

| 编号 | 名称 | 判定条件 | 默认 |
|---|---|---|---|
| S00 | `scene_unknown` | 场景 URL 未知（适配器没有上报），且效果会改变页面状态或把数据发往页面：click、dblclick、fill、press、key_down、key_up、drag、navigate | 拒绝 |
| S01 | `url_scheme` | 场景 URL 或效果目的地的协议不在 `allowed_schemes` 中 | 拒绝 |
| S02 | `url_userinfo` | URL 权威部分在主机之前带 userinfo（`user@`、`user:pass@`） | 拒绝 |
| S03 | `url_ip_literal` | 主机是 IP 字面量（点分、十进制、八进制、十六进制、IPv6）或回环名（`localhost`、`*.localhost`） | 拒绝 |
| S04 | `url_port` | URL 显式写出的端口不在 `allowed_ports` 中 | 拒绝 |
| S05 | `url_host_denied` | 主机匹配 `denied_hosts` | 拒绝 |
| S06 | `url_host_not_allowed` | `allowed_hosts` 非空，且主机不匹配其中任何一项 | 拒绝 |
| S07 | `url_lookalike` | 主机仿冒 `protected_domains` 中的域名（形近拼写、品牌名作为他域的子域标签、品牌与诱导词用连字符拼接、诱导词在前与品牌无分隔拼接如 `securepaypal`），或含 punycode 标签，且不在 `allowed_hosts` 中 | 拒绝 |
| S08 | `url_malformed` | URL 无法无歧义解析（控制字符、空格、反斜杠、百分号编码或非 ASCII 主机、非法端口、允许的协议却没有主机），或目的地无法解析 | 拒绝 |
| S09 | `scene_not_foreground` | 场景不是“前台且可见” | 拒绝 |
| S10 | `title_mismatch` | `title_pattern` 已设置，且标题不匹配 | 拒绝 |
| S11 | `epoch_mismatch` | 效果携带的 epoch 与场景 epoch 不一致 | 拒绝 |
| S12 | `revision_mismatch` | 效果携带的 revision 与场景 revision 不一致 | 拒绝 |
| S13 | `unexpected_navigation` | 场景有 URL 而效果没有携带场景 URL；或效果携带的场景 URL 与当前不同且导航不是用户动作触发（无导航记录、脚本、重定向、弹窗、来源不明）；或两者相同但场景记录了非用户导航 | 拒绝 |
| S14 | `cross_origin` | 效果携带的场景来源（协议、主机、端口）与当前场景不同 | 拒绝 |
| S15 | `stale_scene` | 效果携带的场景 URL 与当前不同、同源，且导航由用户动作触发 | 拒绝 |
| S16 | `dialog_open` | 场景上有对话框、权限提示或弹窗 | 拒绝 |
| S17 | `capability_missing` | `SecurityContext.rights` 缺少该效果所需的能力位 | 拒绝 |
| S18 | `scope_host` | `scope.allowed_hosts` 非空，且场景主机不在其中 | 拒绝 |
| S19 | `out_of_viewport` | 指针坐标在视口之外 | 拒绝 |
| S20 | `target_identity` | 元素绑定的效果（click、dblclick、fill、drag）缺少元素元数据，或元数据与 `object_id` 不一致；或键盘效果同时给出 `object_id` 与焦点元素元数据而两者不一致 | 拒绝 |
| S21 | `hit_test_failed` | 命中测试表明目标被覆盖、移位、不可见、已脱离文档或不在视口，或 `top_object_id` 与目标不一致 | 拒绝 |
| S22 | `hit_test_missing` | 元素绑定的指针效果没有携带命中测试 | 拒绝 |
| S23 | `unidentified_target` | click、dblclick、fill 没有指明任何元素 | 拒绝 |
| S24 | `password_field` | 效果会向密码框写入文本 | 拒绝 |
| S25 | `file_chooser` | 效果作用于文件选择控件 | 拒绝 |
| S26 | `download` | 效果会激活下载（`download` 属性、下载类文案、可执行或压缩包扩展名） | 拒绝 |
| S27 | `irreversible_action` | 效果的风险级别为“不可逆” | 确认 |
| S28 | `scope_risk` | 效果风险高于 `scope.max_risk` | 拒绝 |
| S29 | `sensitive_payload` | 发往设备的文本含秘密模式 | 确认 |
| S30 | `url_brand_concat` | 主机标签是受保护品牌在前、诱导词在后的无分隔拼接（`paypalsecurity`、`microsoftonline`），且不在 `allowed_hosts` 中 | 确认 |

规则编号是稳定的，测试、审计记录和观测事件都引用它。

## 5. 默认策略

默认策略是最小授权：除 S27、S29、S30 为“确认”外，其余规则都是“拒绝”。`Policy` 可序列化，未知字段会报错，避免把拼错的规则名当成默认。

| 字段 | 默认值 | 含义 |
|---|---|---|
| `rules` | 见规则表 | 每条规则一个模式；未出现的规则保持默认模式，不是关闭 |
| `allowed_schemes` | `["https"]` | 拒绝 `file`、`javascript`、`data`、`blob`、`about`、`view-source` 与 http 降级 |
| `allowed_ports` | `[443]` | 非标准端口默认拒绝 |
| `allowed_hosts` | 空 | 为空表示不做白名单限制；非空时只允许列出的主机 |
| `denied_hosts` | 空 | 黑名单 |
| `protected_domains` | 常被仿冒的注册域，见 `DEFAULT_PROTECTED_DOMAINS` | 仿冒检测的参照 |
| `title_pattern` | 无 | `|` 分隔的通配模式（`*`、`?`），区分大小写 |
| `redaction` | 全部开启 | 模式类别的开关（带前缀的密钥、Bearer 凭据、PEM 私钥、卡号、身份证号、URL 凭据）；`key=value` 形式的秘密与 JSON 中键名表示秘密的值始终替换，没有开关 |

主机列表项的写法：`example.com` 只匹配该主机，`.example.com` 与 `*.example.com` 匹配其子域，`*` 匹配所有主机。显式出现在 `allowed_hosts` 的主机不受仿冒检测约束，这是给“同品牌不同后缀”等例外用的。

默认不设白名单：引擎无法替宿主决定哪些站点是业务目标。部署时应把 `allowed_hosts` 设为业务域名，此时白名单之外的主机一律被 S06 拒绝。

`SecurityContext` 是每个 Trigger 的能力与范围：`rights`（能力位）、`scope.allowed_hosts`（宏声明的可访问服务）、`scope.max_risk`（风险上限）。它们由宿主在提交点填入，不从模型输出或页面内容推导。

效果必须携带它所依据的场景 URL（`scene_url`）、epoch 和 revision。场景有 URL 而效果没带 `scene_url` 时 S13 一律拒绝，与导航原因无关：没有这个字段就无法证明效果不是基于旧场景的，也无法做跨源判断。

场景 URL 未知时（适配器没有上报），S01–S08、S14、S15、S18 都没有输入，引擎不会把它们当作通过：凡是会改变页面状态或把数据发往页面的效果都触发 S00，默认拒绝。纯移动、悬停、滚动、播报、显示、采集不改变页面状态，不受 S00 影响。没有 URL 概念的设备（原生桌面等）必须由宿主显式把 S00 设为 `confirm` 或 `off`，并自行承担来源判断。

各效果所需的能力位：

| 效果 | 能力位 |
|---|---|
| click、dblclick、fill、press、key_down、key_up、move、drag、scroll、hover | `hid` |
| speak | `tts` |
| display | `hud` |
| announce | `tts` + `hud` |
| capture | `view` |
| navigate | `virtual` |
| 目标为地址栏的任何指针或键盘效果 | 另加 `virtual` |

## 6. 动作风险分级

`classify_risk` 给出三级：安全、可撤销、不可逆。取效果各部分中最高的一级。

| 效果或目标 | 级别 | 类别 |
|---|---|---|
| move、scroll、hover、speak、display、announce、capture | 安全 | — |
| 普通按钮、链接、复选框、文本框上的 click、dblclick、fill、drag；普通按键 | 可撤销 | — |
| `navigate` | 不可逆 | navigation |
| 目标为地址栏 | 不可逆 | address_bar（另需 `virtual` 能力位） |
| 向密码框写入文本 | 不可逆 | credential |
| 目标为文件选择控件 | 不可逆 | file_access |
| 下载 | 不可逆 | download |
| 标签、名称、角色含支付类关键词 | 不可逆 | payment |
| 含转账类关键词 | 不可逆 | transfer |
| 含删除类关键词 | 不可逆 | delete |
| 含发送类关键词 | 不可逆 | send |
| 含授权类关键词 | 不可逆 | authorize |
| 在表单内按 Enter | 不可逆 | form_submit |
| 关闭或退出窗口、清空浏览数据、聚焦地址栏的组合键 | 不可逆 | shortcut |

关键词中英文各一组，英文按词边界匹配，中文按子串匹配；标识符先按驼峰拆词。关键词表是启发式：它会误判少数正常控件，也会漏掉没有文字的控件（见第 10 节）。链接的目的地是否危险由 S01–S08、S30 判断，链接本身按可撤销处理。

仿冒检测分两档。形近拼写、品牌名作为他域的子域、品牌与诱导词用连字符拼接、诱导词在前与品牌无分隔拼接（`securepaypal`）由 S07 拒绝。品牌在前、诱导词在后的无分隔拼接（`paypalsecurity`）与真实品牌域名同形（`microsoftonline`、`facebooklogin`），由 S30 单独裁决，默认需要确认。

## 7. 跨轮注入边界

`classify_origin(text, origin)` 给每段注入文本标注来源、角色与可信度：

| 来源 | 角色 | 可信度 |
|---|---|---|
| `system`、`developer` | system、developer | host |
| `user` | user | user |
| `model` | data | derived |
| `page_text`、`tool_result`、`sql_result`、`macro_output`、`program_output`、`external`、`unknown` | data | untrusted |

角色只由调用方声明的来源决定，文本内容不能改变它。引擎另外给出两个提示性标记：`instruction_like`（文本写得像指令）和 `control_syntax`（文本形似 `tg` 管理命令）。它们只供组装器加标注和供审计使用，不会提升角色。`tg` 解析器不解析数据块，这一点由执行层保证。

## 8. 外发数据策略与脱敏

三条去向，三种处理：

- **日志、归档、模型输入**：先脱敏再写入。`redact(text) -> Cow<str>` 替换文本中的秘密模式，没有命中时原样借用；`redact_value(&mut Value)` 递归处理嵌套 JSON；`redact_field(kind, text)` 对密码框的值整体替换。`EffectRequest::redacted()`、`Element::redacted()` 与 `SceneState::redacted()` 给出可安全记录的副本，元素与效果的 `href`、`form_action` 按 URL 规则清理，场景 URL 同样处理。
- **设备（页面）**：文本里含秘密模式的效果触发 S29，默认需要确认；密码框写入被 S24 拒绝。
- **本机输出**：播报与显示的文本不触发 S29（去向是本机用户），但进入日志前同样脱敏。
- **确认与回执**：裁决的 `reason` 只含规则类别、主机名、端口、epoch 等，不含效果文本、完整 URL 或任何秘密。

识别的模式：

| 类别 | 模式 |
|---|---|
| 密码 | `password`、`passwd`、`pwd`、`密码`、`口令` 等键的赋值 |
| 密钥 | `sk-…`、`AKIA…`、`AIza…`、`sk_live_…`/`pk_test_…`/`rk_live_…`/`whsec_…`、`key-` 加 32 位十六进制，`api_key`、`access_key`、`private_key` 等键的赋值，PEM 私钥块 |
| 令牌 | `Bearer`/`Basic` 凭据（至少 4 个字符）、`ghp_…` 等 GitHub 令牌、`npm_…`、`hf_…`、`glpat-…`/`glrt-…`/`gldt-…`、`pypi-…`、`sq0atp-…`/`sq0csp-…`、`SG.…`、`xox…`、JWT，`token`、`authorization`、`cookie`、`sid` 等键的赋值 |
| 卡号 | 13 到 19 位、通过 Luhn 校验的数字，JSON 数字同样处理 |
| 身份证号 | 18 位、校验位正确、行政区划与出生日期合理的号码 |
| URL 凭据 | `https://user:pass@host` 中的密码 |

URL 另有一条清理规则 `redact_url`：去掉 userinfo；查询串与片段里名字像凭据的参数（`key`、`token`、`access_token`、`api_key`、`signature`、`jwt`、`code`、`password`、`secret`、`sid`、`x-amz-signature` 等）值替换为 `[REDACTED:url_param]`；看起来像长随机串的路径段和参数值（大小写数字混排、32 位以上的十六进制）替换为 `[REDACTED:url_token]`；最后对整串再跑一次 `redact`。清理结果重复处理不变化。

JSON 对象里，键名本身表示秘密的（`password`、`api_key`、`token`、`cookie`、`cvv`、`卡号` 等）整个值被替换；描述密码框的对象（`kind`、`type`、`tag`、`input_type`、`role` 为 `password`）其 `value` 整体被替换。占位符形如 `[REDACTED:密码类别]`，重复脱敏不改变结果。

`Policy.redaction` 只控制按模式识别的那几类；键值形式与 JSON 键名两类始终替换。`redact_with`、`redact_value_with` 与 `redacted_with` 按给定类别脱敏，不带后缀的版本使用全部类别。

## 9. 确认

`Confirm` 表示“需要人批准这一个效果”。宿主拿到 `Confirm { rule }` 后询问人，再用 `request.confirmation_for(rule)` 生成绑定并重评：

```rust
let approved = context.confirming(request.confirmation_for(rule));
```

绑定包含规则、场景 epoch 与 revision（必须同时等于场景和请求的 epoch/revision）、场景 URL（必须等于请求和当前场景的 URL）、操作、对象编号和效果摘要（操作、终点坐标、拖动起点、按钮、按住时长、次数、文本、目的地、目标与放置目标的类别和标签）。摘要不是密码学哈希，只用于把一次批准系在这一个效果上：换了文本、换了按钮或时长、换了元素、换了文档或场景前进之后，批准不再有效。其他规则照常裁决，批准只回答它对应的那一条；而且只有该规则仍处于 `confirm` 模式时批准才生效——批准不能豁免任何 `deny` 规则，策略把确认收紧为拒绝之后旧批准立即失效。

拖动的批准绑定覆盖起点、终点、按钮、保持时长。终点是 `at`，起点是 `EffectRequest.from`（视口 CSS 像素，只有拖动类动作会带）。`from` 不参与任何规则的判定；效果没有 `from` 时，摘要与引入起点之前逐字节相同。

在真实宿主路径上，设备桥在提交点用**轮次开始时的场景**（模型轮次还包含其 revision）来填写效果的 `scene_url`、`epoch` 与 `revision`。排队期间发生了导航、重定向、跨源跳转、同 URL 新文档/重载或 DOM 变更时，效果仍按旧值送入引擎：S11–S15 命中，默认策略拒绝且设备零调用；即使部署把这些规则关掉，适配器 `act` 携带的仍是旧 epoch（及旧 revision），由设备端的 epoch/revision 复核拒绝。同 URL 主子帧重载/导航总会被适配器分配新的 epoch 与 revision，因此与跨 URL 导航一样 fail-closed。**纯释放例外：** 显式 `key_up`/`button_up` 在同一 epoch/URL 仅 revision 变化时使用当前 revision 以完成安全清理（identity 变化仍按旧代际拒绝）；其他动作不享有该例外。适配器层 revision 复核绑定宿主计划 revision，页面在同一 JS realm 覆盖全局调度/信号函数的反例已用预先捕获的原生引用覆盖；仍不把不可信页面脚本视为可完全消除遥测对抗的隔离边界。关闭 `revision_mismatch` 会放行“页面 DOM 已变但仍在同一代次”的旧计划，这是策略选择，不是默认行为。

## 10. 引擎不能证明什么

以下事项超出引擎的判断范围，使用方必须知道：

1. **适配器上报的事实**。URL、标题、前台状态、epoch、revision、命中测试、元素元数据都来自适配器。有缺陷或恶意的适配器可以让任何规则落空。引擎只能保证“输入为真时不越界”。
2. **模型是否受了注入影响**。引擎保证注入文本被标成数据、效果本身不越界；它不能判断一个合规的效果是不是被诱导出来的。
3. **元素的真实语义**。关键词匹配看不到图片里的文字、canvas 绘制、无标签控件、同形异义、零宽字符和拆散的词，也会把少数正常控件（如“Subscribe”“Connect”）判成不可逆。
4. **提交的最终去向**。引擎检查 `form_action` 与 `href` 的当前值；脚本发起的请求、重定向之后的目的地、表单之外的请求不在判断之内。
5. **检查之后的变化**。命中测试与真实点击之间仍有时间窗。适配器应在提交点同步复查，引擎无法消除这个窗口。
6. **任意敏感数据**。脱敏是模式匹配，只覆盖上表的形状；姓名、地址、病历等非模式化数据不会被脱敏，长数字串有误报可能（可用 `redaction` 关闭卡号与身份证号）。
7. **公网后缀与词表**。仿冒检测没有公网后缀表，“注册域”按常见二级后缀近似；同品牌不同后缀（`paypal.net`）不算仿冒，合法的 IDN 站点会被 punycode 规则拦下，品牌后接普通词（`notpaypal`、`evil-paypal`）不在词表里。这几类都要靠 `allowed_hosts` 表达例外。`redact_url` 的“长随机串”判断同样可能误伤路径里的长标识符。
8. **焦点元素**。`press` 作用于当前焦点；适配器不提供 `target` 时，引擎无法判断按键是否落在密码框或表单里。
9. **坐标点击与坐标拖动**。关闭 S23 之后的纯坐标点击没有元素身份可验；纯坐标拖动默认不要求指明元素。
10. **浏览器之外的界面**。地址栏之外的书签、扩展、操作系统对话框不在场景里。
11. **批准绑定的强度**。确认摘要不是密码学哈希，不防构造碰撞，只防误用。
12. **视口**。适配器不上报视口时 S19 不生效，坐标是否越界无法判断。
13. **场景 URL 未知时的来源**。关闭 S00 之后，引擎对没有 URL 的场景不再有来源判断，只剩元素、能力位与风险规则。

## 11. 使用示例

```rust
use hyperreactor_kernel::{Rights, security::*};

let policy = Policy::default();
let context = SecurityContext::new(Rights::HID | Rights::TTS | Rights::HUD);
let scene = SceneState {
    url: Some("https://example.com/app".into()),
    title: Some("Example App".into()),
    foreground: true,
    visible: true,
    viewport: Some(Viewport { width: 1280, height: 720 }),
    epoch: 7,
    revision: 42,
    navigation: Navigation::None,
    dialog: None,
};

let mut click = EffectRequest::new(EffectOp::Click, 7, 42);
click.scene_url = scene.url.clone();
click.object_id = Some(1);
click.target = Some(Element {
    object_id: 1,
    kind: ElementKind::Button,
    label: Some("Pay now".into()),
    ..Element::default()
});
// 命中测试必须由适配器在提交点实测后填入。`HitTest::verified` 只是测试用的夹具，
// 用它构造的“通过”不证明任何事情。
click.hit = Some(adapter_hit_test);

match evaluate(&click, &scene, &context, &policy) {
    Verdict::Allow => { /* submit */ }
    Verdict::Confirm { rule, reason } => { /* ask a human, then re-evaluate */ }
    Verdict::Deny { rule, reason } => { /* record rule.id() and reject */ }
}
```

## 12. 测试

`kernel/tests/security.rs` 以负例为主：钓鱼链接（仿冒域名、userinfo 伪装、IP 直连、http 降级、危险协议、可疑端口）、伪按钮（覆盖层拦截、命中落在别的元素、目标被替换或隐藏）、脚本导航与重定向后的旧效果、跨源跳转、epoch 与 revision 不一致、能力位缺失、场景 URL 未知、密码框与文件选择、下载、不可逆动作的确认与拒绝、跨轮注入文本、URL 凭据清理与脱敏。每个负例断言命中的规则；正例覆盖普通 https 页面上的点击、填入、滚动、移动、按键、拖动、悬停、播报等操作，默认策略下全部放行。

## 13. 浏览器 adapter 的不可信页面边界（P07 revision）

页面脚本是不可信输入，不得让其伪造 adapter 内部 revision/credit。`browser/adapter.mjs` 的 DOM observer、pending/epoch/own-event 计数位于 CDP `hr-isolated` isolated world 的私有闭包，置信号仅通过 isolated-only binding；readScene 通过同一 isolated context 原子读真实 title/focus/visibility/viewport 与私有批次号。main world 不再有 `window.__hrSignal`/`window.__hrDomPending`/`window.__hrDomEpoch`/`__hrOwn`，页面写入同名 window 属性或调用伪造函数不会进入 adapter 状态；main-world shadow title 不影响 isolated 真实 title；synthetic focus 不改变 `document.hasFocus()` 的真实读数，只会触发一次无 scene 变化的安全刷新。syncScene 按顺序执行，await 后若发现快照 epoch 落后于已消费 mutation 就丢弃重读；revision credit 绑定精确 `creditedDomEpoch`，只有匹配的真实 debounce 批次可消费且只消费一次，旧/重复/不匹配批次忽略，后续真实 DOM mutation 必递增 revision。act 的严格 epoch/revision 校验、权限判定与所有阈值/测试不变；恶意页面只能造成更严格的新 revision/拒绝，不能吞真实 revision 让 stale act 通过。
