# Linux AT-SPI 原生能力

`desktop.linux_atspi` 已由 [`aad-linux`](../../crates/aad-linux) 内置到 Rust CLI 和 MCP
server，不再通过 Python/NDJSON worker 注册。Rust provider 使用 `atspi` 与 `zbus` 连接
当前用户的 accessibility bus。

公开动作包括 `inspect_session`、`list_applications`、`snapshot`、`find`、`focus`、
`invoke`、`set_text`、`select`、`check`、`toggle`、`expand`、`collapse`，以及显式的 `type_text`、
`pointer_click`、`pointer_gesture`（右键、中键、双击、滚轮、悬停，位置是元素内比例）、`drag`、
`key_chord`、`capture_target`。观察、输入、截图分别受 `desktop.observe`、
`desktop.input`、`desktop.capture` 权限控制。所有写动作都基于未截断快照中的 target，
派发前重新抓树并核对原生 identity 与语义 fingerprint；多义、过期或无法验证时失败关闭。

`desktop.linux_atspi.select@1` 接受 `target`、`locator` 和 `option`。X11 上的 GTK 3 组合框用
`Selection.GetSelectedChild(0)` 回读当前选项。只在两次观察的父节点链、菜单、选项顺序、身份和当前选择一致时，
才按菜单中的行号向组合框调用一次 `Selection.SelectChild`。具体用法见[控制会话](../../docs/control-sessions.md)。

`desktop.linux_atspi.check@1` 需要 `target`、`locator` 和布尔值 `checked`。
X11 上只接受 GTK 3 的 `click` 或 Qt 5 的 `Toggle`（同一控件还列出 `SetFocus`，不会调用它）。
核对复选框状态和原生动作后，只有状态不同时才派发一次，并向同一个 AT-SPI 对象回读。
Qt 5 的混合态能同时带有 `Checked` 和 `Indeterminate`，此时 `states.checked` 返回 `null`。

录制用 `watch` / `collect` / `release`：AT-SPI 信号报告文本修改、勾选和焦点，XTest helper 的
`record-input` 用 XRecord 报告落在目标进程窗口上的点击、滚轮和按键（只读，不注入），合成步骤见
[统一控制与远程会话](../../docs/control-sessions.md#录制)。

## Selecting a GTK 3 option on X11

Run `aad find <resource> --role combo_box --name "Size"` and check for `select`.
The node lists labels in `options` and the current selection in `value`.
Run `aad do select <resource> --name "Size" --option "Large" --execution background`.
In control, MCP or a saved step, use `{"type":"select","option":"Large"}` as the action.

Only closed, non-editable GTK 3 combos with a single current choice and a complete, flat list of up to
100 items qualify. Labels must be nonblank, at most 1024 characters and free of control characters.
Use an exact, unique, enabled label. Repeated labels are ambiguous even when one row is disabled.
Qt 5 and Wayland do not offer this action.

An existing match returns `submitted: false`. Otherwise the provider sends one request without opening
the menu or sending keys. It checks the selected object immediately and again after 200 ms within the
original deadline. If either check fails or the request is interrupted after dispatch, the effect is
`unknown`. Observe again before deciding what to do. The provider never retries the selection.

## 原生 helper

AT-SPI 语义动作在 Rust 进程内直接调用。X11 键鼠输入和截图保留最小 C++ helper，因为它们
是独立的进程/效果边界：

```sh
plugins/linux_atspi/build_x11_xtest_helper.sh
plugins/linux_atspi/build_x11_capture_helper.sh
```

Debian/Ubuntu 构建依赖为 `g++ pkg-config libx11-dev libxtst-dev`。CLI 默认从同目录的
`.build/` 或发布包旁查找 helper，也可用 `AAD_LINUX_XTEST_HELPER`、
`AAD_LINUX_CAPTURE_HELPER` 指定可信路径。helper 不调用 shell、`xdotool` 或 `uinput`。

XTest helper 另有 `window-info` / `window-action`（EWMH 窗口动作并读回状态）、`paste`（持有 CLIPBOARD、
只给目标进程、Ctrl+V、交给脱离的 restorer 恢复原内容）、`clipboard-read` 与 `global-key`；控制会话的
`capture` 复用截图 helper 并直接返回 PNG，`read_text` 对它运行 Tesseract。语义与限制见
[`linux-kde-x11-driver.md`](../../docs/architecture/linux-kde-x11-driver.md)，效果验证：

```sh
tests/linux/run-linux-parity.sh   # 另需 xfwm4 x11-utils xclip tesseract-ocr tesseract-ocr-eng
```

XTest 输入和目标截图要求明确的 `XDG_SESSION_TYPE=x11` 与可连接的 `DISPLAY`，不以 KDE、GNOME、
XFCE 等桌面名称决定是否可用。Wayland 会话仍拒绝，即使存在 XWayland 的 `DISPLAY`。
输入仍在派发前检查目标 PID、同用户身份以及对应的焦点或 AT-SPI element-at-point
（`drag` 起点终点都查）；窗口管理动作另需窗口管理器提供相应 EWMH 能力。首个输入事件后的失败
一律报告 `DRIVER.UNKNOWN_EFFECT`，helper 失败时会先松开已按下的键和按钮。`key_chord` 只接受
修饰键（ctrl、shift、alt、super）加一个主键（字母数字、F1–F24、方向、Enter、Tab、Esc 等命名键）。
`capture_target` 只截取 fresh 语义 target 的可见区域，经 Host 的 run-scoped
`ArtifactStore` 返回 PNG，不接受任意坐标或全屏截图，也不会隐式调用 OCR。

`drag.path` 支持同一观察、同一元素内最多 32 个中间锚点，起终点及每个锚点均用归一化比例。
要求 helper 声明 `anchored-drag-path`；缺失时拒绝该组合，空路径保留原拖拽行为。
按下前检查全部点，每段移动前重新抓取 AT-SPI 树并检查前后点，释放前再核对终点；helper
同时验证已绑定 X11 窗口的 PID、几何和命中。窄 scope 的路径额外读取所属完整窗口用于遮挡
检查（最多 5000 节点、128 层，截断则拒绝），不扩大可操作成员。可见的其他分支覆盖锚点时
保守拒绝，不假设 toolkit 的命中结果或节点顺序能证明堆叠关系。

该私有协议通过请求唯一 nonce 和严格序号配对验证/ACK。只读 AT-SPI worker 即使阻塞，
helper 和主循环仍独立检查取消与截止时间，先释放本次持有的键鼠；迟到 worker 不再发送 ACK。
窗口完整树不等于像素级遮挡证明，未暴露在无障碍树中的覆盖层仍受 toolkit 可见性和 X11
窗口命中能力限制。逐段完整抓树也有开销：本机小 Qt fixture 的两中间点路径约 0.7 秒，
surface scope 加完整窗口检查约 1.1 秒，不代表复杂应用或 32 点路径的性能。

helper 声明 `anchored-drag-between` 时，Linux provider 另公开内部 `drag_between`；控制会话
仍使用普通 `drag` 和两端各自观察得到的 target。provider 保留每个已解析应用最新一份观察，
最多 16 份、300 秒，输入尝试后整组失效；读写调用串行，等待也受取消和期限约束。
两端各自保持原 scope、身份、指纹、位置和完整观察，每次移动前都重新验证两端。
源点移动后、按下前再查一次，避免悬停弹层绕过检查；窗口移动、遮挡或取消时释放本次持键。

跨资源版本仅提供内部直线，最大轴距离不超过 4096 屏幕像素，不接受自定义 `path`。
沿途逐像素检查 X11 窗口归属，只允许两端窗口、X 根窗口、已核实同用户的桌面窗口，
以及经 WM 身份和 X 客户端归属核实的两端装饰边框（外扩不超过 64 像素）。其他应用、弹窗、
未知无 PID 或 override-redirect 窗口均拒绝；按下和释放仍必须命中真实端点 client。
无障碍树未暴露的同窗口覆盖层仍存在 toolkit 可见性限制。真实 Qt 两进程传递精确 MIME 数据
并显示接收结果约需 4.8 秒，不代表文件管理器跨应用任务或所有 WM 装饰已验收。

## 验证

CI 使用纯 Rust driver 和 [`qt_atspi_fixture.cpp`](../../tests/linux/qt_atspi_fixture.cpp)，
在私有 Xvfb/session bus/AT-SPI bus 中使用 xfwm4 提供窗口管理器身份和外框，验证应用枚举、snapshot/find、语义写值、XTest
Unicode 输入、中心点点击和目标截图，并经 `aad do` 验证双击和 Ctrl+A 后输入：

```sh
tests/linux/run-rust-atspi-fixture.sh
```

该 fixture 证明受控 Qt5/X11 路径，不把结果外推到任意桌面、Wayland、锁屏或提权界面。
完整边界见 [`linux-kde-x11-driver.md`](../../docs/architecture/linux-kde-x11-driver.md)。

`pwsh -File tests/linux/verify-x11-session.ps1` 在私有 Xvfb 中切换桌面名称，回读实际点击事件和目标
PNG，并确认 PID、键盘焦点、Wayland 会话拒绝条件仍生效。它验证协议条件，不代表真实桌面管理器
的完整验收。**[待验证] GNOME X11 / XFCE 真机**还需分别检查应用文本输入、焦点切换、遮挡截图、
窗口激活和剪贴板恢复；当前真实桌面效果证据来自 KDE Plasma/X11。

`pwsh -File tests/linux/verify-x11-drag-path.ps1` 在私有 Xvfb 独立回读实际轨迹，并检查坏 ACK、
EOF、超时、取消、窗口移动、遮挡和已有按键的拒绝/释放；
`pwsh -File tests/linux/verify-native-drag-path.ps1 -Aad target/debug/aad -InputHelper /absolute/path/to/x11_xtest_helper`
使用新建 Qt 窗口，通过公开控制入口验证逐段锚点、完整窗口和窄 scope、真实 sibling overlay
与取消释放，并输出独立事件、动作结果及耗时。

`pwsh -File tests/linux/verify-x11-cross-drag.ps1` 的私有 Xvfb 15 项检查包含双 PID 实际轨迹、
可信与伪造 frame、单像素外部窗口、悬停覆盖、取消/超时释放和等待校验时外部新持键；
`pwsh -File tests/linux/verify-native-cross-drag.ps1 -Aad target/debug/aad -InputHelper /absolute/path/to/x11_xtest_helper`
使用两个独立 Qt 进程，通过公开入口核对精确 MIME 数据、可见结果、取消/移动释放及悬停遮挡零按下。
