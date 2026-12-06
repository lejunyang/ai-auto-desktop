# X11 拟人拖放 GTK 验收

验收对象是 `drag` 动作上可选的 `input_timing`：先不按键移到源，停稳后按下，再沿持按曲线
加速、减速并回正到目标，停稳后抬起。实现提交为 `8dbc44d`，两端同一次新鲜观察为 `cf9ca35`，
预算与释放复核为 `43ccb84`、`51905d4`、`a72b075`，解析与失败路径为 `d1e2a75`，
本轮补验基线为 `feat/x11-timed-drag@6391da7`。协议与回执字段见
[control 会话文档](../control-sessions.md#x11-输入时序)。

本轮只补真实 GUI 验收；拟人拖放代码未改。默认直线拖放与 `input_timing` 省略时的旧路径不变。
本轮接续 `feat/x11-timed-drag@6391da7`，同步 main 后基于合并提交 `9b809c8` 及其后的验收脚本提交。

## 夹具保持原样

复用 `verify-x11-decorated-input.py --drag-fixture default both`：一个 680×400 的 GTK 窗口，
源列表行与目标槽位在同一客户区，源行可拖拽、目标槽可接收。**默认 GTK 拖拽图标和默认热点
都不改动**，图标会像原 T10 失败时那样盖在持按路径上，所以通过即证明拖拽反馈窗口不再被当成
目标变化。只移动图标热点（原 T10 里的对照）不属于本验收。

脚本在独立 Xvfb（`:118` 起）、私有 D-Bus、xfwm4 和 GTK 3.24.38 中运行，持有独占
`/tmp/aad-study-gui.lock`。禁止对 `DISPLAY=:10` 注入。

## 脚本检查什么

`verify_x11_timed_drag.py` 从 CLI、control、MCP 的正常入口发起真实拖放，并用独立的
XRecord 进程记录按下、途中移动和释放的 X11 时间戳。

| 检查 | 证明 |
| --- | --- |
| 默认直线拖放 ×5 | 旧路径不变，一次按下一次释放，目标一次放置，源行移出 |
| `speed` 1 与 2、固定种子 42 各 ×5 | 同种子计划逐项复现；速度 2 的 `approach_ms`、`carry_ms` 中位数更短；每次一次放置 |
| 成功样本回执 | `input_timing` 与 `input_progress` 对得上：`total = approach_moves + carry_moves + 2`、`delivered=total`、`down_attempted`、`up_confirmed`、`released`、`cleanup_motion=false` |
| 两端事件 | 按下点等于源中心，最后一个持按移动点和释放点等于目标中心；持按轨迹离开过直线再回正 |
| 普通浮层遮挡（夹具 `obstructed`） | 停下，原地释放，`effect` 为 `unknown`/`not_applied`，`drops=placements=0`，源行仍在 |
| 跨进程遮挡（同脚本另起 POPUP 盖住持按中段） | 同上；approach 与两端保持清晰，遮挡只落在持按曲线中段 |
| 按下前取消 | 只发生接近移动，没有按下/释放，零放置 |
| 按下后取消 | 有一次按下，释放点不在目标，零放置，回执 `released` |
| 按键已被按住 | 零输入拒绝，`effect=not_applied`，零放置 |
| 中断后恢复 | 紧接着一次正常拟人拖放成功，证明释放与清理到位 |
| CLI `do drag --human` | 回执与事件和 control 一致 |
| MCP `control_act` | 用 MCP 自己的观察目标；全树 schema 禁裸坐标；`input_timing.seed` 上限与 `speed` 下限符合契约 |
| MCP `run_steps` / `save_workflow` / `run_workflow` | 内联步骤一次放置；保存后 `describe_workflow` 带回 `input_timing`；窗口移位后重新观察、按名称定位仍一次放置 |
| CLI `aad run` 回放 | 保存的移位工作流经 `step_input_timing` 回读一次放置 |
| 版本与哈希 | 记录 `git` 提交、`aad --version`、helper `describe`、GTK 版本与 aad/helper/脚本/夹具的 SHA-256 |

每个用例前后从夹具主循环独立回读状态（`drops`、`placements`、`source` 剩余行数、
`destination` 是否接收），成功状态固定为 `{"drops":1,"placements":1,"source":0,"destination":true}`。

## 复现

准备 GTK 3、PyGObject、Xvfb、D-Bus、xfwm4、xdotool 和 X11/XTest 开发包。
使用 PowerShell 7，从仓库根目录运行：

```powershell
osdk exec -- cargo build --locked -p aad-cli
pwsh -NoProfile -File tests/linux/verify-x11-timed-drag-gui.ps1 -Output target/drag-validation/acceptance -BuildHelper
```

`-SampleCount` 调整每个成功组次数（默认 5）；`-Aad`、`-InputHelper` 指向其他构建。
脚本每次创建独立 XDG、租约、录制与配置目录，退出时结束自建进程并删除临时目录。
输出保留 `checks.ndjson`、`samples.ndjson`（逐次回包与 XRecord 轨迹）、`public-replies.ndjson`、
`environment.json`（版本与哈希）、`processes.log` 和 `summary.json`。

## 本轮状态

离线部分已就绪：脚本通过 `py_compile`，`x11_pointer_events.c` 增加 X 服务器时间列后
`-std=c11 -O2 -Wall -Wextra -Werror` 编译通过。headless 协议测试
`verify-x11-timed-drag.ps1` 与 `verify-x11-helper-protocol.ps1` 在合并后仍通过。

真实 GUI 矩阵等待拟人打字 GUI 实测（运行 `r0mxbe0u3698057ab69e`）清理并交回独占桌面后执行，
本轮不启动 GUI。**下列结果尚未采集，不能当作已通过：**

| 待验证项 | 期望 |
| --- | --- |
| 默认直线 ×5 | 5/5 一次放置 |
| 拟人 `speed` 1/2、种子 42 各 ×5 | 10/10 一次放置，计划逐项复现，速度 2 更短 |
| 普通浮层、跨进程遮挡 | 均停发、原地释放、零放置 |
| 按下前后取消、按键已按住 | 零放置，释放与清理正确，随后正常拖放成功 |
| CLI / control / MCP / 原生工作流 / 移位回放 | 各入口一次放置，回执字段一致 |

## 当前限制

拟人拖放的结论只在私有 Xvfb + xfwm4 + GTK 3.24.38 上成立。Qt 等其他工具包的拖拽图标、
窗口装饰差异与 Wayland 沿用首版设计，标 [待验证]。
中途失败不补发移动或按键去撤销拖放；起点停留阶段失败时释放可能被应用当成一次点击，
所以回包保持 `effect: unknown`。调用者以进度回执和应用真实状态为准，不自动重放。
