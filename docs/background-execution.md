# 后台执行

人在电脑前打字时，让 aad 在旁边操作别的窗口或网页，不占用鼠标、键盘焦点、最前面的窗口和剪贴板。
**没有把握不打扰的动作，在发出任何输入之前就拒绝**，不会悄悄改成前台执行。

## 怎么用

| 入口 | 写法 | 管多大 |
| --- | --- | --- |
| 命令行单步 | `aad do invoke <资源> --name "保存" --execution background` | 这一步 |
| 跑工作流 | `aad run <文件> --execution background` | 整个工作流 |
| MCP 工具 | `control_act` / `control_collect_table` 带 `"execution": "background"` | 这一次调用 |
| MCP / 远程服务 | `aad mcp --allow-input --execution background`，`aad control serve` 同样 | 整个会话，客户端不能改回前台 |
| 环境变量 | `AAD_EXECUTION=background` | 这个进程里的所有命令 |

- 几处同时给出时取更严的一个；`AAD_EXECUTION` 写错会直接报错退出，不会按前台执行。
- 不写 `execution` 时行为和以前一样，回答里也不多任何字段。写 `foreground` 只多出下面的回执。
- 工作流允许运行的脚本和插件是你自己的代码，不在管辖范围内。直接调用驱动动作的步骤只放行“只看不动”的。
- 后台会话里 `browser_open` 要带 `headless: true`（独立桌面除外）。即使新浏览器没有窗口，也不能用 `close_running: true` 关闭现有浏览器。要保留原窗口，可用[只读观察或独立实例](browser-recording.md#开始录制)。
- `AAD_EXECUTION=background` 同样约束命令行。在共享桌面上，`aad browser record start --browser` 和 `aad browser download-export` 需要 `--headless`，`aad-browser` 只能用 `--profiles` 查询。后台禁止 `--kill-browser`，在独立桌面也一样。用 `aad watch` 观察已开启 CDP 的浏览器时只传 `--cdp-port`，省略 `--browser`。
- 后台会话拒绝全局快捷键，`desktop_launch` 只在独立桌面上可用。

## 哪些动作可以

| 程序 | 可以 | 拒绝 |
| --- | --- | --- |
| Chromium 网页（CDP） | 点击（含双击、右键、带位置和修饰键）、填值、打字、按键、选择、勾选、滚动、悬停、导航、上传、开关标签页 | 长按、拖拽、把页面切到前面、复制粘贴类快捷键，在链接、按钮或下拉框上按回车和空格（改用点击、选择） |
| Windows：Win32、WinForms | 按钮、勾选、列表项、标签页的默认动作，填值，滚动，在文本框里打字，文本框和列表的单个按键 | 组合键、下拉框、鼠标点击、获得焦点 |
| Windows：WPF | 默认动作、填值、滚动 | 打字、按键（控件没有自己的窗口，收不到） |
| Windows：Electron 等 Chromium 内核的程序 | 页面里的默认动作、填值、滚动 | 链接、下拉框、浏览器自己的菜单按钮 |
| Linux X11：GTK 3 | 填值，按钮和菜单项的默认动作，用 `check` 勾选或取消勾选，用 `select` 设置收起的单选组合框 | 用 `invoke` 打开下拉列表（列表会接走按键） |
| Linux X11：Qt 5 | 填值，按钮的默认动作，用 `check` 勾选或取消勾选 | 选择组合框选项等其他动作 |
| 无界面的浏览器 | 全部 | 无 |
| macOS、Wayland、Firefox、其他界面库 | 无 | 全部，还没有验证过 |

Linux 上，`aad do check <资源> --name "自动换行" --checked false --execution background`
会取消勾选。已取消时不派发。只用节点列出的 `check`，不会用鼠标或空格键补做。

GTK 3 上，`aad do select <资源> --name "字号" --option "大" --execution background`
直接选择组合框中的“大”。先用 `aad find` 查看控件的 `options` 和 `value`。
选项要按完整标签唯一匹配。已有弹窗、可编辑的组合框或不完整的列表都不能用这个动作。
Qt 5 的列表可以报告已选中一行，组合框的值却没变，因此不开放。

拒绝时返回 `CONTROL.BACKGROUND_UNAVAILABLE`，`effect` 是 `not_applied`。`details.reason` 说原因，
`details.background_actions` 列出这个元素在后台能做的动作：

| `reason` | 含义 |
| --- | --- |
| `requires_foreground` | 要把窗口切到最前面才能做 |
| `shared_input` | 要用人正在用的鼠标或键盘 |
| `shared_clipboard` | 要借用剪贴板。Linux 上全选也算，它会占住鼠标中键粘贴的内容 |
| `unverified_action` | 没有验证过这个动作不打扰人 |
| `unverified_application` | 没有验证过这个程序或系统 |
| `session_is_background` | 会话只允许后台，请求却要前台 |

## 后台填值和草稿

在以下普通文本框上，后台 `fill` 会在派发前核对本次观察的值和当前值。空字符串可以比较。
内容变了、读不到或任一次读取不完整时，返回 `effect: not_applied`、`details.dispatched: false`。
请检查现有草稿，确认仍要整段替换后再重新观察并操作。不要自动重试。

| 适用范围 | 完整读取上限 | 拒绝码 |
| --- | --- | --- |
| Linux X11 的 GTK 3、Qt 文本框（AT-SPI 的 `text`、`entry`） | GTK 3 为 4096 个 Unicode 标量，Qt 5 为 4096 个 UTF-16 单元 | `DRIVER.FILL_CONFLICT` |
| 有窗口或无法确认无窗口的 Chromium（CDP）的 `textarea` 及 `text`、`search`、`tel`、`url`、`email` 输入框 | 4096 个 UTF-16 单元 | `CONTROL.FILL_CONFLICT` |

网页在同一次脚本调用里比较并写入。观察时或写入前，文本框所在的 `fieldset` 禁用了这个控件，后台填值也会拒绝。
AT-SPI 在刷新整棵树后还会单独复核目标是否仍可编辑、值是否完整且未变。
最后一次读取和写入是两次调用，两者之间仍可能发生编辑。
检查只比较两个时点的内容，不判断谁做了修改，也看不出改动后又恢复原值的情况。
富文本（`contenteditable`）、其他控件、已确认无窗口的浏览器和前台填值仍按原有方式处理。

## 回执

指定了 `execution` 的动作会多出两个字段：

```json
{
  "execution": {"mode": "background", "channel": "control_messages"},
  "interference": {
    "pointer": "unchanged", "keyboard_focus": "unchanged", "active_window": "unchanged",
    "workspace": "unknown", "clipboard": "unchanged",
    "target_took_over": false, "compared_over_ms": 240
  }
}
```

- `channel` 是走的路：`accessibility`（无障碍接口）、`page`（网页自己的事件或浏览器命令）、
  `page_input`（浏览器只发给这个页面的输入）、`control_messages`（只发给那一个控件的窗口消息）。
- `interference` 是动作前后的对比，后台动作做完再看 0.2 秒。人自己也在动，所以 `changed` 不一定是 aad 造成的；
  中间一闪而过的打扰、更晚才弹出来的窗口都看不到。**能不能后台做由上面的清单决定，回执只作旁证。**
- 被操作的窗口还是跑到了最前面时，返回 `CONTROL.BACKGROUND_INTERRUPTED`，`effect` 是 `applied`：
  动作已经生效，不要重试。常见的是网页弹出确认框（Linux 上由窗口管理器决定）。

## 几处和前台不同的地方

- **网页点击**：浏览器收到真实的鼠标按下会把自己的窗口提到最前，触摸也一样。后台改由页面自己派发一整套
  指针和鼠标事件，`isTrusted` 是 `false`；只认真实点击的页面（例如弹窗、全屏）不会响应。
- **新标签页**：点到 `target=_blank` 的链接时，页面照常处理点击，标签页由 aad 在后面打开。
- **网页打字和按键**：发之前告诉页面“你有焦点”，之后在会话连着这个页面期间保持，否则刚弹出的候选列表会关掉。
- **Windows 文本框**：在光标处插入，发完读回来核对；读不出变化时按错误返回。单个按键只确认送到了，效果要重新观察。
- **网页确认框**：Windows 上可以在后台接受或关闭；Linux 上关掉它会把焦点还给浏览器，所以拒绝。

## 独立桌面（Windows）

想让 aad 自己开程序、又一个窗口都不想看见时，给它一张单独的桌面：

```powershell
aad mcp --own-desktop --allow-input --allow-launch charmap.exe
```

`aad control serve` 也支持。这张桌面不会显示出来，也收不到鼠标键盘：

- 上面只有它自己启动的程序。你桌面上的窗口它看不到，你也看不到它的。
- 能观察、截图和做上表里的后台动作；要用鼠标键盘的动作照样拒绝。
- 可以启动程序，也可以打开带窗口的浏览器。平时的后台会话不行，因为新窗口会跑到最前面。
- 服务结束时，上面的程序跟着结束，没保存的内容会丢。
- 从那里读不到你的鼠标和最前面的窗口，回执里这几项是 `unknown`。

有两件事它隔不开：

- **剪贴板是共用的。** aad 不会去用，但程序自己可以改它。
- **只开一份的程序会跑到你面前。** 已经在你桌面上运行的程序，再启动一次往往只是叫醒原来那个，窗口开在你的桌面上。
  这时回答里是 `window_appeared: false`。新版记事本这类应用商店程序没有试过。

## 验证

`crates/aad-control/tests/background_e2e.rs` 开一个“人”的窗口不停打字，同时执行每个动作，要求每个按键都到达、
窗口一直在最前、鼠标和剪贴板没变，并核对动作真的生效。流水线在这些环境上跑，浏览器各测“旁边”和“完全盖住”两种摆法：

| 环境 | 覆盖 |
| --- | --- |
| Windows Server 2025 桌面，Chrome | 网页、WinForms、WPF、Chrome 窗口的无障碍接口 |
| Ubuntu，X11，xfwm4 | 网页、GTK 3、Qt 5 |

另外单独跑过：Windows Server 2022；Linux 的 openbox（Xvfb 下实测 GTK 3 组合框、GTK 3 和 Qt 5 复选框）；Windows 11 上一个看不见的独立桌面
（没有人打字，只核对动作生效），那里还试过 VS Code 的切换标签、填写和按钮。

还没有验证：macOS、Wayland、Qt 6、GTK 4、WinUI 和 UWP 程序、
Windows 客户端系统上有人打字的情形，以及离开电脑几分钟以后。

本地运行（会在当前桌面上打字，要用没有人在用的桌面）：

```sh
cargo test --locked -p aad-control --test background_e2e -- --ignored --test-threads=1
```

`AAD_TEST_CHROME` 指向 Chromium；Linux 上另需窗口管理器、AT-SPI、`AAD_TEST_QT`
（由 `tests/linux/qt_atspi_fixture.cpp` 编译）和 Python 的 GTK 3。
