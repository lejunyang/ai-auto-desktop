# Linux KDE/X11 AT-SPI Rust 驱动

> 当前实现位于 `crates/aad-linux`。本机 KDE/X11 的历史验收证据截至 `1733e58c`。
> `window-geometry-proof-v1` 的验收环境和待验项见[平台能力验收矩阵](../testing/platform-capability-matrix.md)。

## 能力与实现

`desktop.linux_atspi` 由 CLI/MCP 直接注册，Rust 使用 `atspi`/`zbus` 连接当前用户 session
中的 accessibility bus。公开动作包括 `inspect_session`、`list_applications`、`snapshot`、
`find`、`focus`、`invoke`、`set_text`、`toggle`、`expand`、`collapse`，以及显式
`type_text`、`pointer_click`、`pointer_gesture`、`drag`、`key_chord`、`paste`、`capture_target`、
`capture`、窗口动作 `minimize`/`maximize`/`restore`/`close_window`/`activate`，和不锚定元素、
需单独授权的 `clipboard_read`、`global_key`。

生产代码不扫描 `/proc` 寻找其他用户的 bus，不猜测其他 session；环境、session bus、AT-SPI
registry 或平台 profile 不满足要求时返回 `DRIVER.UNAVAILABLE`。`inspect_session` 仍可返回
有界诊断，但不会把其他动作伪装成可用。

`list_applications` 在同一预算内并发读取应用属性。属性读取超时的条目保留可用的身份和已读到的字段，
并附上 `application_responding: false`、`cause`、`hint`。缺少可选属性本身不会触发这个标记。
按选择器观察时，若尚未确认多义且有超时应用仍可能匹配，驱动返回 `DRIVER.ACTION_FAILED`，
在 `details` 中标明该应用的总线名、对象路径、进程号（若已知）和恢复提示，避免误选其他应用。

## snapshot、locator 与写前复核

应用按 PID/name/toolkit 等已声明字段精确选择；零匹配和多匹配都失败关闭。树抓取受
`max_depth`、`max_nodes` 和单次 children fan-out 硬上限约束。节点保留 AT-SPI bus/object path
identity、语义字段、状态、bounds、动作和 provenance；protected 值不读取。
Qt 5 的密码控件可能返回文字角色 `text` 而数字角色为 `PasswordText`；因此先读取数字角色
并据此标记保护，再决定是否读取文本。读取不到数字角色时不猜测它是普通字段。

`find` 只接受未截断快照。写动作必须同时携带 target 与原 locator，driver 以原预算 fresh
capture，重新唯一定位，并核对原生 identity、进程归属和语义 fingerprint。元素消失、变成
多义、被替换或无法证明一致时不会派发。`toggle`、`expand`、`collapse` 只在状态与 canonical
native action 同时满足受测映射时公开；Qt Widgets 按钮仅在唯一 `Press` 可用时公开 invoke。
控制会话可用已观察节点建立 scope，fresh capture 和动作复核保持同一范围；规范的 AT-SPI
null 子引用会被过滤，深度、节点预算和真实读取失败仍产生明确截断原因。

## Qt 坐标与窗口绑定

Qt AT-SPI 可能返回逻辑坐标，XTest 和根窗口截图需要物理像素。`597656c` 对每个窗口分别
校准，保留原始 AT-SPI bounds，并在观察中标记 `coordinate_space: screen_physical`。
匹配要求同用户的实际进程、完整应用顶层窗口清单、准确标题及双向唯一性。每次捕获用本次采集的
顶层 AT-SPI 和 X11 客户区几何建立候选清单。目标需要双向唯一的 client。其他顶层窗口的
候选即使彼此难以区分，只要都有可读的几何且都与目标的证明无关，目标就能绑定。
最小化窗口用其可证实的客户区几何参与排歧。合成输入坐标映射仅使用可见的 X11 client。
公开节点和操作授权仍限定在请求的 scope。只接受 X11 会话和有界、近似均匀的比例；元素边缘向内取整，
AT-SPI 命中查询将物理落点逆变换回相应窗口的逻辑坐标。

KDE 的 `_NET_WM_NAME` 可含应用后缀，故同时允许准确 `WM_NAME`。STRING 按 ISO-8859-1、
UTF8_STRING 按严格 UTF-8 解码；COMPOUND_TEXT 在有界 C++ helper 进程使用 Xlib 规范转换，
只有完整、无损、单字符串结果可用，且须匹配同一 XID 与原始属性字节。未知编码、截断和
歧义均不猜测。旧 helper 没有转换结果时，对需要该标题的窗口拒绝合成输入。

动作、截图和窗口操作还会复核原生对象、PID、XID 与两套几何；窗口移动或缩放变化后须
重新观察。不能证明坐标时保留语义观察及可用 native invoke/fill，移除合成输入和窗口动作，
拒绝按未知坐标截图。X11 读取使用单 worker 和截止时间，迟到结果丢弃，不累积阻塞线程；
缓存最多 32 个窗口、512 个 Qt bus 身份，超过身份上限需创建新会话。

`4c3e955` 的公开入口测试在本机单显示器上验证 Qt 1/1.5/2 倍应用缩放下的真实点击、F2
与按钮截图；同名歧义、窄 scope 不能消除歧义、非 X11 门禁也通过。后者仅是环境标签
拒绝测试，不是 Wayland 验收。8 项私有 Xvfb 标题检查通过；Dolphin 中文目录窗口里的
中文重命名，以及 KWrite 中文文件窗口的全选/粘贴/保存，均经独立磁盘回读确认。
混合 DPI 多显示器、旋转、热插拔与真实 Wayland **[待真机验收]**，非 Qt 缩放不能套用此结论。

## X11 helper 与 Artifact

AT-SPI 语义调用在 Rust 进程内完成。显式键鼠输入与截图使用固定路径的最小 C++ helper：

- `type_text`：聚焦并验证窗口后，以 XTEST 提交有界 UTF-8 文本；缺省 `unicode` 模式拒绝
  Fcitx5 组合输入。显式 `mode: "keys"` 则通过当前输入法发送已有布局按键；
- `pointer_click`：由 fresh bounds 计算中心点，经 AT-SPI subtree hit-test 与 X11 PID/focus
  复核后提交左键；
- `capture_target`：只截取 fresh 语义 target 的可见矩形，拒绝全屏、任意坐标、protected
  子树与遮挡，PNG 通过 run-scoped `ArtifactStore` 返回；`capture` 是同一检查与截图，
  直接返回 base64 PNG，供控制会话的 `control_capture` 使用，并把调用者的观察放回（读不消耗观察）。
  遮挡按堆叠顺序判断：窗口管理器 frame 里位于 client 之下的装饰/背景窗口不算遮挡，之上的才算。

helper 不调用 shell、`xdotool` 或 `uinput`；剪贴板只在 `paste` 与 `clipboard_read` 中经 X11
selection 协议访问（见下文）。观察前通过无输入的 `describe` 协商 XTest helper 协议和功能，
旧 helper 会显示 `DRIVER.HELPER_INCOMPATIBLE` 并移除不支持的合成动作，语义调用仍可用。
明确发生在派发前的拒绝保留 `not_applied`；首次输入/指针事件后的不确定失败按 `DRIVER.UNKNOWN_EFFECT` 处理；
成功仍须 fresh snapshot 验证。截图不会自动触发 OCR。

锚定键盘输入要求 helper 声明 `focus-info`、`window-focus`、`atomic-key-dispatch` 和
`window-geometry-proof-v1`。Linux 观察按结构父链
记录顶层窗口。helper 将 AT-SPI 顶层范围与同 PID 的 X11 客户区和可信窗口管理器外框比较，
在两类候选的并集中确认唯一 client。初次比较要求宽高相等，原点各轴最多相差 2 px。外框必须
是 EWMH 窗口管理器实际拥有的客户窗口祖先，每边最多外扩 64 px。窗口管理器的检查窗口未提供
`_NET_WM_PID` 时，通过 XRes 读取该窗口所属 X client 的本地 PID，仍要求进程与 helper 同用户。
`_NET_FRAME_EXTENTS` 存在时
须与实际外扩一致。Qt 坐标校准继续使用客户区。

观察私有保存 client、实测客户区和外框链。键盘、粘贴、带修饰键的指针动作、直线与分段拖拽和
跨资源拖拽在派发时传回证明。helper 重读并逐字段核实，窗口移动、父框替换、外扩变化或候选
歧义都会拒绝旧证明。键盘焦点仍须位于 client 或其子窗口。指针命中仍按元素与 scope 检查，
同窗路径以客户窗口为界。持键或拖拽过程中继续复核，条件失效时释放本动作已经按下的键钮。
旧请求继续按客户区匹配。旧 helper 不提供依赖证明的合成动作，普通 AT-SPI 语义调用及原纯指针
入口仍可用。

Unicode 和 keys 模式按字符抓取 X 服务器，在同一段内复核焦点并提交按下和释放。
组合键及指针修饰键每次按下都在抓取内复核和提交。Ctrl+V 在同一段内提交，剪贴板服务在段外进行。
持键等待、字符间隔都在抓取外。临时键码的安装和归还各自短暂抓取 X 服务器，归还时在同一次抓取内回读键表。
失焦时停在下一次按下前，仍会释放本动作已按下的键。

`key_chord` 按当前 XKB 组和锁定修饰选键，不按 US 键位。修饰键要求键表中对应的真实修饰位
（Ctrl 为 Control、Shift 为 Shift，Alt/Super 为 Mod1–Mod5 之一）。主键按“当前组 + 锁定修饰 +
组合中除 Shift 外的修饰”翻译出的符号匹配，字母不分大小写；Shift 只选同一键的大小写或层级。
同时记下该键在完整状态（含 Shift）下产生的符号，即应用实际读到的符号；字母在完整状态下也必须仍是
所请求的字母（大小写皆可），否则拒绝。`shift,1`、`shift,tab` 仍指打出 1、Tab 的那个键。
例如 us,de 停在 de 组时 `ctrl,z` 按 de 的 Z 键，应用收到 Ctrl+Z 而非 Ctrl+Y。
当前状态产生不了的键（如 us,ru 停在 ru 组时的 `ctrl,a`）在首次按下前拒绝：
`unsupported_keyboard_mapping`（`DRIVER.ACTION_UNSUPPORTED`），helper 不切组、不改锁定、不改键表。
动作前已有外部按住或锁存的修饰键时以 `input_already_held` 拒绝，原持键保留。每次按下和持键期间
复核组、锁定、键表（主键两种状态下的符号都要不变，只改 Shift 层也算变化）以及“当前按住的修饰位只来自本动作已按下的键”。任一变化即停止后续按下，
只释放本动作按下的键，回执 `effect=unknown`。

XTest 回执的 `input_progress` 包含 `unit`、`delivered`、`total`、`proven_window` 和 `released`。
单位为字符、物理键、组合键、粘贴快捷键或按钮按下。`delivered` 记录已确认提交的笔数，控件实际内容仍以 fresh snapshot 为准。
`proven_window` 是派发时已复核的 X11 窗口 ID，无窗口证明时为 `0`。`released` 由 X11 回读，表示本动作按下的键钮已松开。
部分派发失败仍返回 `effect=unknown`，进度放在错误 `details` 中。进程完成清理并输出进度时，取消和超时回包也携带该记录。
保密字段的错误只返回脱敏结果。

新版 Rust 为 Unicode 输入开启借码通知。helper 确认借码后，在首次请求焦点证明前发出
`keyboard_mapping` 事件（`state=borrowed`），此时还没有派发按键。
结束时的 `input_progress` 帧附带归还结果，只有收到有效借码通知时才采信。
若只收到借码标记，Rust 回报 `restore=unknown`，不等待守护进程，也不根据退出状态推断已恢复。
公开回执只保留[归还状态和检查范围](../control-sessions.md)，不含字符、键码或键表内容。

`type_text` 的 Unicode 与 keys 模式每笔派发前都向 Rust 请求控件焦点证明。`paste` 和
`key_chord` 在各自首次按下前请求一次。后端直接对观察到的 AT-SPI 总线名与对象路径调用
`GetState`，确认节点仍为 Focused、Enabled、Sensitive，并复核总线连接的 PID。证明通过
才确认这一笔。helper 在空闲时等待确认，随后通过 X11 server grab 再校验窗口并提交输入。
这三条路径额外要求 helper 声明 `anchored-type-text`，`type_text` 还要求 `text-event-barrier`。
带修饰键的指针动作仍按观察目标的实时命中与窗口级键盘焦点校验。

Unicode 与 keys 模式在每笔完整释放后、申请下一笔的控件证明之前，向绑定窗口发送
`_NET_WM_PING` 并等候该次回执。GTK3 从同一 X 事件队列处理按键抬起和这个探测，因此抬起时同步发生的同窗
切焦会先于下一笔 AT-SPI 证明。等待在 server grab 外执行，每笔最多 250 ms，也受动作期限
和取消约束。窗口未声明该协议时在派发前拒绝。回执缺失时停止打字，回包保留
`details.helper_code=text_stroke_unconfirmed` 和已派发笔数。[EWMH 窗口协议](https://specifications.freedesktop.org/wm/latest/ar01s06.html)

末笔使用临时键位时也要等回执，收到后才恢复键表。回执超时时先恢复键表，再返回已派发进度和失败原因。
末笔使用布局自带键位时可以直接完成，例如 Return 提交后立即关闭窗口。

复核发现同窗换焦时会在下一次按下前中止。尚未派发时返回 `DRIVER.FOCUS_LOST / not_applied`。
已有派发时返回 `DRIVER.UNKNOWN_EFFECT / unknown`，`details.cause` 为
`focused_element_changed`。跨窗换焦可看 `details.helper_code=focus_owner_changed`。
`details.input_progress` 记录 helper 已派发的笔数 `delivered`、计划笔数 `total`、
已验证窗口及释放状态。这个计数以本机派发为准。读取字段的实际内容需要重新观察。

每笔按下前都会重新验证观察节点的焦点。窗口回执覆盖原生事件队列，应用异步安排的控件
焦点变化仍可能发生在证明之后。字段实际收到的内容可重新观察确认。长文本可将 `timeout_ms`
提高到 30000，或在支持时用 `fill` 直接替换值。超时后先结合 `input_progress` 和重新观察的值确认进度。

显式 keys 模式额外要求 `type-text-keys`，只从当前 XKB group 和锁定状态中寻找现有键位与
Shift 组合，不创建 Unicode 映射、不使用剪贴板、不切换输入法；无法表示的字符在整个字符串
派发前拒绝。每笔按键复核窗口、PID、键位和状态，拒绝抢占外部持键，取消或变化时仅释放自己
按下的键。这个模式提交按键，最终文字由输入法决定；调用者可在 fresh 观察后发送锚定的
space/enter 选择候选，不能把 `submitted` 当成候选已确认。

本机 `verify-fcitx-physical-keys.ps1` 在新 Qt 窗口里使用已配置的微软双拼：`nihk` 产生可见
“你好”候选，space 后 Qt 的 `QInputMethodEvent` commit、字段值与 fresh AT-SPI 一致，
同时验证默认 Unicode 模式拒绝组合。截图只裁剪自己的前台测试窗口。测试显式选择并恢复
原方法，生产路径不会切换输入法；本机全拼虽已安装但未加入当前列表，未修改列表冒充覆盖。
私有 Xvfb 另验证已有键位、Caps、缺字拒绝、错误窗口、外部持键、取消与焦点/状态/键位变化。
其他方案、候选翻页和复杂组合 **[待真机验收]**。

非空 `drag.path` 要求 `drag`、`anchored-drag-path`、`window-geometry-proof-v1`、
`window-focus` 与 `cooperative-cancel`，最多 32 个同一观察、同一元素内的归一化中间锚点；
起点和终点比例必须显式给出。按下前逐点检查，每段前完整 fresh AT-SPI 复核原生身份、
fingerprint、状态、原始 bounds 及前后点，释放前再查终点。窄 scope 另以最多 5000 节点、
128 层读取所属完整窗口，只用于遮挡校验，截断则拒绝；该私有读取不扩大授权成员或发布为
当前观察。其他可见分支覆盖锚点时保守拒绝，包括 disabled 覆盖层，因为 Qt 在鼠标抓取期间
可能继续把命中结果报告给原控件。未被 toolkit 暴露的非原生覆盖层仍不能保证被识别。

helper 每段先发带请求唯一 nonce 和顺序号的验证请求，收到对应 ACK 后才移动，并独立复核
X11 窗口/PID/几何/命中。Rust 只读 worker 不占主循环；AX 调用阻塞时取消和截止时间仍可
触发 helper 释放，迟到结果不再 ACK。每个 backend 同时只保留一个此类 worker，尚未退出的
只读请求会阻止新路径。

普通 X11 直线拖拽要求 helper 同时声明 `drag`、`anchored-straight-drag` 和 `window-geometry-proof-v1`，
并携带起终点冻结的窗口几何证明。helper 在首次派发、按下、停留、每段移动和释放时复核两端的身份和几何，
按当前阶段核对鼠标落点的顶层命中。同应用双窗之间的中间段可以经过根窗口空白和两端已证明的 WM 外框，
按下和释放分别要求命中源和目标客户区。只检查源 X 客户端在按下后新建并映射的 override-redirect 临时窗。
可跳过的窗口须有空输入形状，或标为 `_NET_WM_WINDOW_TYPE_DND` 并有同源的活跃 `XdndSelection`。
helper 跳过这些图标后仍检查下方的真实遮挡。
修饰键额外要求源窗口焦点。派发后发现端点失效会停止移动，
释放本次按下的按钮，并返回 `DRIVER.POINT_NOT_PROVEN` 和 `unknown`。缺少能力时直线拖拽在输入前
返回 `DRIVER.HELPER_INCOMPATIBLE`，需同时升级 aad 和 helper。

在 X11 会话中，Linux provider 为每个已解析应用保留最新一份观察，合计最多 16 份，每份在
300 秒后过期。输入尝试使整组观察失效。使用旧 helper 的 X11 会话也适用这套保留规则。
Wayland 会话仅保留该 provider 的最新一份观察。所有入口共用可取消、有期限的调用门禁，
防止并行观察在输入期间重新发布有效目标。

X11 helper 同时声明 `anchored-drag-between`、`window-geometry-proof-v1`、`window-focus` 和
`cooperative-cancel` 时，Linux provider
额外启用双观察 `drag_between`。控制层继续使用 `drag`，分别保留起终点的
snapshot/revision/locator、scope 授权与输入租约。
双端 fresh 校验使用独立只读状态，仍通过 nonce/序号 ACK 与 helper 连接；源点 hover 后、
按下前，以及每段移动和释放前均复核两端身份、指纹、bounds、窗口与命中。
等待期间只读系统调用即使阻塞，helper 仍独立执行 deadline/cancel 与自有键鼠释放。

跨资源拖拽不接受非空 `path`；内部直线最大轴距离为 4096 屏幕像素，分 12 次移动。
每段逐像素检查所经窗口，仅允许两端 client、X 根、已核实同用户桌面和两端可信 WM frame。
与同应用直线拖拽共用 X11 命中检查，穿过源 X 客户端在本次按下后新建并映射的已核实拖拽图标，
继续检查图标下方的窗口。AT-SPI 复核两端窗口内的覆盖分支，顶层窗口的叠放顺序由 X11 检查。
frame 必须为端点的真实祖先、与 WM check 窗口属于同一 X 客户端，且每侧外扩不超过 64 像素；
未知装饰、外部应用和其余 override-redirect 覆盖均保守拒绝。down/up 只能发生在端点 client。
带修饰键时保持源窗口键盘焦点要求；不隐式切换到目标窗口。已有或等待期间新按下的外部键鼠不接管。

## 截图、OCR、窗口、粘贴、剪贴板与全局快捷键

与 Windows 同一组会话操作与授权（`--allow-input`、`--allow-clipboard-read`、
`--allow-global-keys`、`--allow-launch`），只在本平台可做到的范围提供：

| 能力 | 实现 | 拒绝 / 限制 |
| --- | --- | --- |
| `capture` | 上述 X11 root XGetImage，按 fresh bounds 裁剪 | protected 子树、被别的窗口或子树外可见节点覆盖、非 showing 均拒绝；最小化窗口不可截 |
| `read_text` | 会话对 capture 的 PNG 运行 `aad-ocr`（Tesseract，`prlimit` 资源限制）；BCP-47 映射为 traineddata（en→eng、zh-Hans→chi_sim 等） | 没有 tesseract 或 prlimit 时 `reads` 不列 `read_text`，调用返回 `DRIVER.OCR_UNAVAILABLE`；缺语言数据时同码并列出 `available_languages` |
| 窗口动作 | EWMH 窗口管理器按顶层观察中冻结的 client 与外框证明执行最小化、最大化、恢复、激活或关闭，最多 3 秒读回 `WM_STATE`、`_NET_WM_STATE`、`_NET_ACTIVE_WINDOW` 或窗口是否消失 | 最小化窗口在几何仍能唯一对应时可恢复。几何失配时隐藏窗口动作，证明失效时拒绝派发。状态没达到时返回 `DRIVER.UNKNOWN_EFFECT` |
| `paste` | helper 先只读保存 CLIPBOARD 的现有格式（单项不超过一次请求、合计 ≤32 MiB）。控件焦点证明通过后，在同一次 X server grab 内复核窗口焦点和原 owner、用服务器时间戳接管 CLIPBOARD 并派发 Ctrl+V。只向目标焦点窗口所属的 X client 提供文字（核对 `_NET_WM_PID` 或 X resource-id 基址）。 | 原剪贴板有 owner 但无可保存的格式、接管前 owner 变更或接管未获确认、取不到服务器时间戳时，均在派发前报 `DRIVER.CLIPBOARD_BUSY`。`error.details.helper_code` 分别为 `clipboard_unreadable`、`clipboard_owner_changed`（接管未获确认为 `clipboard_busy`）、`clipboard_timestamp_unavailable`。内容超限报 `DRIVER.CLIPBOARD_TOO_LARGE`。目标未取数报 `DRIVER.PASTE_NOT_CONSUMED`，effect 为 unknown。protected 元素不提供该动作。 |
| `clipboard_read` | 读 CLIPBOARD 的 UTF8_STRING（否则 STRING），有界 | 带 `x-kde-passwordManagerHint`（KDE / KeePassXC 的密码标记）时 `DRIVER.CLIPBOARD_PROTECTED`；INCR 大选区 `DRIVER.CLIPBOARD_TOO_LARGE` |
| `global_key` | XTest 组合键发给当前焦点，不锚定元素 | 拒绝 Ctrl+Alt+Backspace（X zap）、Ctrl+Alt+Delete、Ctrl+Alt+L、Super+L（`DRIVER.KEY_RESERVED`）；结果 `verified: false` |
| `launch` | 会话直接以 argv 启动白名单程序（`setsid`，不经 shell），按 AT-SPI 应用的 PID（或 `/proc/<pid>/exe` 的文件名）等待其出现 | shell、`xdg-open`、`gio` 等即使在白名单里也拒绝；不可执行文件拒绝 |

首次文字取数成功后，helper 继续响应同一已验证目标 client 的格式和元数据请求，直到
250 ms 请求静默或总交付窗口达到 2 秒；每批最多处理 32 个事件，使焦点、取消和截止时间
检查持续执行。控件焦点证明被拒绝时，剪贴板仍由原 owner 持有。确认已接管后会再次检查取消和截止时间。
这一检查决定是否发键，已接管的剪贴板都会进入恢复流程。恢复进程有独立的
会话和 2 秒交接期限，成功后持有原内容的副本，直到另一客户端复制或满 1 小时。恢复时
再次确认临时 offer 仍为 owner，保留用户后续的复制。原先无 owner 时释放临时 offer 即可。
回包的 `clipboard_restored` 说明交接结果，取消或派发后失败时可从 `error.details` 取得该结果。

构建 helper：

```sh
plugins/linux_atspi/build_x11_xtest_helper.sh
plugins/linux_atspi/build_x11_capture_helper.sh
```

## 验证

对于 Dolphin 这类遗漏内联编辑框的无障碍树，后端在观察前只订阅当前应用唯一 D-Bus sender
的 focused 事件，不退为全桌面订阅。事件只提供对象引用；随后仍须核对连接 PID、GetApplication、
完整父链、真实 Text/Entry/PasswordText 角色、EditableText 接口、当前焦点及几何包含关系，
才能把编辑框补入观察。PasswordText 不读取 value；缺失的中间父节点仅作只读 context，
不能用于操作、find、截图或扩大 scope。切换应用和关闭后端时退出监听。
尚未开始观察前就已打开、且之后没有发焦点事件的编辑框不保证发现。
本机 Dolphin 已完成 F2→发现编辑框→中文重命名→磁盘回读；虚拟 table 的不完整父链仍拒绝 scope。

几何绑定改动前（证据截至 `1733e58c`），`verify-window-focus.ps1` 在本机运行两个同 PID Qt 窗口，
刻意模拟过期的 AX Focused 位与无效果的 focus 动作。错误窗口的操作被拒绝，两个实际事件计数均为零。正确聚焦或激活后，
对应窗口独立回报一次按下、一次释放。`verify-x11-window-focus.ps1` 在私有 Xvfb 复现旧
PID-only 判定的缺口，并验证新窗口绑定、子窗口焦点、长按途中同 PID 焦点切换和窗口移动后的释放。

`tests/linux/verify_x11_element_focus.py` 在私有 Xvfb 和独立 D-Bus 中，通过 aad MCP 驱动
GTK 3.24.38 的同窗双输入框。夹具在原框收到首字释放事件后切到相邻框。串行复测中，
main@1733e58c 三次都将余下八字送进相邻框并回报成功。修正后连续三次原框仅有首字，
相邻框无按键或文字，回包为 `focused_element_changed`、已派发 1/9、已释放。布局键路径
同样通过。首次派发前人为切焦时，打字、键组合和粘贴都返回 `DRIVER.FOCUS_LOST`。
通过 X11 剪贴板独立读回原内容。跨进程切焦时另一窗口收到零键，沿用 `focus_owner_changed`。

对比 GTK 实际收到首个和最后一个按下事件的间隔，正常 Unicode 九字为 18.3 ms → 48.5–93.1 ms，
布局键为 30.6 ms → 54.2–109.8 ms。1024 个 ASCII 字符的 MCP 调用为 2.81 s → 6.56–9.64 s，
右侧是三次串行复测范围。并行构建的压力样本中，GTK 曾延迟约 134 ms 才处理首笔释放，
相邻控件收到第二个字符。该样本回报 `delivered=2`，后续输入停止。

用 `taskset` 将夹具和两个后台负载进程固定到同一 CPU。`--scenario stroke-barrier` 在首笔按下时
延后 GTK 的 X 事件队列 35 ms，AT-SPI 仍可应答。在 `4c7c907` 上，Unicode 与 keys 各九次均有字符
进入相邻框。加入回执后，两种模式各九次均只有原框收到首字，回包为 `focused_element_changed`、
已派发 1/9、已释放。将队列延后 450 ms 时，回包为 `text_stroke_unconfirmed`，仍只派发首字。
`--scenario typing-speed` 用默认 Unicode 模式输入 1024 个 ASCII 字符，各跑三次。MCP 耗时
中位数从 6.48 s 降到 5.39 s，GTK 首末按下间隔中位数从 6.14 s 降到 5.07 s。

用同一版本的 aad 和 helper 运行。环境需要 Xvfb、D-Bus、带 PyGObject 的 GTK3 和 xclip。
若要核对旧行为，传入登记版本的二进制并加 `--baseline`。

```powershell
osdk exec -- cargo build --locked -p aad-cli
$env:AI_AUTO_DESKTOP_LINUX_ATSPI_BUILD_DIR = Join-Path $PWD 'target/x11-element-focus'
bash plugins/linux_atspi/build_x11_xtest_helper.sh
foreach ($attempt in 1..3) {
    /usr/bin/python3 tests/linux/verify_x11_element_focus.py target/debug/aad `
        "$env:AI_AUTO_DESKTOP_LINUX_ATSPI_BUILD_DIR/x11_xtest_helper" "target/x11-focus-$attempt"
    if ($LASTEXITCODE -ne 0) { throw "X11 element focus sample $attempt failed" }
}
```

这些测试不证明此前 VS Code 实验每一次输入的实际落点。后续独立 VS Code profile 已通过
`verify-code-paste.ps1`：所有输入走原生观察与操作入口，CDP 只读回选区、实际显示内容和截图，
磁盘读取确认中文替换及 Ctrl+S 保存。重复 focus 未破坏该案例的 Ctrl+A 选区；旧 helper 的
首次文字取数后过早恢复被私有协议回归复现，修复后真实 Code 不再在粘贴后挂起。
`verify-x11-paste-sequence.ps1` 另验证延迟三种文字格式、明确拒绝不支持格式、后续 owner
不被覆盖，以及连续请求仍在交付上限内结束。三条 X11 输入修复合并后，在私有 Xvfb 和独立
D-Bus 中串行复跑默认、`--takeover` 和 `--flood`。三种模式均通过，分别确认原剪贴板恢复、
新 owner 被保留、持续取数时仍在 2.5 秒内结束并恢复原剪贴板。真实 Code 此次取数为 1 次文字和 18 次元数据，
不能把私有三格式案例当成 Code 的实际请求序列。Code 原生指针命中仍需单独解决。

`verify-x11-drag-path.ps1` 的私有 Xvfb 十项检查回读真实轨迹与键鼠释放；
`verify-native-drag-path.ps1` 的本机 Qt 七项检查来自几何绑定改动前（证据截至 `1733e58c`）。
窄 surface scope 外的 sibling overlay 也在覆盖范围内。实际事件确认正向路径三次移动、坏锚点零 down，
几何变化、遮挡或取消后收到 up。
小 fixture 的两中间点整窗口路径约 734 ms，窄 scope 加窗口复核约 1114 ms；取消后的 up
约 3 ms，窄 scope 遮挡后的 up 约 189 ms。这些是本次测试耗时，不能外推复杂应用或 32 点性能。

`verify-x11-cross-drag.ps1` 私有 Xvfb 17 项通过，独立双 PID 窗口回读 12 次持键移动，
验证可信/伪造 frame、单像素外部窗口、悬停覆盖、期限/取消、几何改变与外部持键保护。
`verify-native-cross-drag.ps1` 的本机 Qt 四项通过来自几何绑定改动前（证据截至 `1733e58c`）。
两个独立进程实际传递精确 MIME 数据并改变目标可见标签。取消后 45 ms、窗口变化后 77 ms 内返回并已释放，
悬停覆盖零 button-down。
成功动作约 4840 ms；两端每阶段 fresh 带来的成本不能用私有 Xvfb 协议耗时代替。

`window-geometry-proof-v1` 已在私有 Xvfb、D-Bus 和 bspwm 0.9.10 下复验。Qt 5.15.8 使用
无边框浮动窗口，按键、激活与两类拖拽的 helper 证明中 `frames` 为空。焦点拒绝与按放事件、
同窗逐段轨迹、双进程 MIME 与目标标签、1/1.5/2 倍点击和 F2 文本及 PNG 尺寸均通过。
缩放的歧义和非 X11 拒绝以及局部截图 scope 的覆盖与保护检查也通过。
这些 Qt 夹具禁用桌面平台主题，避免 Qt 在 XFCE 下加载 GTK3 主题并为同一进程注册一个没有控件的
GTK AT-SPI 应用。各脚本的命令见[可以复现的本机检查](../testing/platform-capability-matrix.md#可以复现的本机检查)。

私有 Xvfb、独立 D-Bus、GTK 3.24.38 和 xfwm4 4.18 实测中，带装饰和无装饰窗口的已观察
文本框点击均命中控件。布局键及默认 Unicode 各组 3/3，GTK 按键、逐字变化和 AT-SPI 最终值
一致。带装饰的直线拖放使用默认或自定义拖拽图标时均完成 12 段和一次放置，同进程双窗间也能通过
源窗的标题栏。曲线拖放移开图标热点后，带装饰和无装饰各 5/5，每次 12 段和一次放置。
显式曲线路径遇到遮挡客户窗口命中的默认图标、带装饰的 Qt、其他 WM 及文件管理器完整任务 **[待验证]**。

取消由每次调用显式传入的 `CancellationToken` 贯穿到 Linux backend。调用副本共享当前观察、
焦点订阅与录制状态，取消 token 不写回共享 backend；下一次调用不会继承取消状态。
helper 必须声明 `cooperative-cancel`。Rust 同时轮询子进程、token、截止时间与非阻塞 stdin，
即使 helper 不读取大输入也能取消。取消先发送 SIGTERM，再关闭未完成的输入管道；helper
停止后续字符/按键，释放自己按下的键鼠并恢复剪贴板，最多给清理 3 秒再强制结束。
已派发或被强制结束而缺少完整证据时返回 `unknown`，原观察失效。同步 AT-SPI D-Bus 请求
只在派发前后检查 token，不能承诺中断正在等待的 D-Bus 调用。

`verify-native-cancel.ps1` 在 Qt 应用独立报告实际 down 后通过正式控制入口取消 5 秒长按，
分别确认键、按钮、拖拽提前释放及下一次操作成功。`verify-x11-cancel.ps1` 在私有 Xvfb
确认长文本停止后续字符、全局测试组合键释放、粘贴预读取消不更换原 owner，以及粘贴派发后
取消仍能独立读回原剪贴板。没有用真实全局快捷键操作用户桌面。

CI 在私有 Xvfb、session bus 和 AT-SPI bus 中编译 Qt5 C++ fixture，并使用正式 Rust provider
验证应用枚举、snapshot/find、set_text、XTest Unicode 输入、中心点点击和目标截图：

```sh
tests/linux/run-rust-atspi-fixture.sh
```

截图、OCR、窗口、粘贴、剪贴板、全局快捷键与启动另有私有 Xvfb、D-Bus 和 xfwm4
中的效果验证，每一项都以可观察结果判定（截图尺寸等于窗口 bounds、Tesseract 读出标签文字、粘贴后
字段值变化且 xclip 读回原剪贴板、全局 Ctrl+A/Backspace 清空焦点字段、最大化后应用自己报告的
宽度变大、最小化/还原经窗口管理器往返、启动的白名单程序作为 resource 出现、close_window 后进程退出）：

```sh
tests/linux/run-linux-parity.sh
```

历史隔离环境（WSL2 Ubuntu 22.04、Xvfb、openbox 3.6、Qt 5.15、tesseract 4.1）通过上述脚本。
2026-11-07 本机 KDE/KWin 真机另通过 Qt 窗口动作和截图、与 Klipper 共存的中文粘贴及恢复、
KWrite 编辑保存、系统设置搜索、Dolphin 选择手势、密码框替换和清空；范围及剩余失败见
[能力补齐计划](../plan/capability-completion-2026-11-07.md)。
`verify-x11-session.ps1` 在私有 Xvfb 中验证 KDE/GNOME/XFCE/无标签均能真实点击和截图，
同时验证 PID、焦点和 Wayland 拒绝；更换标签不等于验证相应桌面的窗口管理器。
**[待真机验收]** GNOME/XFCE 桌面、GTK3/4 paste、混合 DPI 多屏及复杂输入法场景。

fake backend 单元测试继续覆盖状态映射、toggle/expand/collapse、stale/truncated、deadline、
错误归一和 Artifact 边界。既有 KDE/KCalc 探索结果属于历史资格证据；当前自动门禁以仓库内
非 Python Qt fixture 为准。登录管理器、锁屏、其他用户会话、提权界面和 Wayland 输入均不
受支持。
