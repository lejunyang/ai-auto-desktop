# X11 拟人拖放 GTK 验收

验收对象是 `drag` 动作上可选的 `input_timing`：先不按键移到源，停稳后按下，再沿持按曲线
加速、减速并回正到目标，停稳后抬起。实现提交为 `8dbc44d`，两端同一次新鲜观察为 `cf9ca35`，
预算与释放复核为 `43ccb84`、`51905d4`、`a72b075`，解析与失败路径为 `d1e2a75`，
本轮补验基线为 `feat/x11-timed-drag@6391da7`。协议与回执字段见
[control 会话文档](../control-sessions.md#x11-输入时序)。

本轮补真实 GUI 验收，并修正一处只影响显式 `path` 曲线的判定：拖拽反馈图标已由当前拖拽
窗口跟踪证明时，不再用持按路径的顶层命中覆盖它（`fd7b895`）。默认直线拖放与 `input_timing`
省略时的旧路径不变，真实遮挡仍拒绝。本轮接续 `feat/x11-timed-drag@6391da7`，同步 main 后
基于合并提交 `9b809c8` 及其后的验收脚本提交。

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
| 默认直线拖放 ×5 | 旧路径不变，一次按下一次释放，12 段移动，目标一次放置，源行移出 |
| 默认图标的显式曲线 ×5 | 原 T10 失败样本：12 个路径点全部走完，最后一个移动和释放落在目标中心，一次放置；热点不移动 |
| 显式 path 源目标不同 | `CONTROL.INVALID_REQUEST`，零输入（XRecord 无按下/释放），零放置 |
| `speed` 1 与 2、固定种子 42 各 ×5 | 同种子计划逐项复现，持按点序列也逐项相同；速度 2 的 `approach_ms`、`carry_ms` 中位数更短，X 服务器实测的接近/持按时长也更短；每次一次放置 |
| 成功样本回执 | `input_timing` 与 `input_progress` 对得上：`total = approach_moves + carry_moves + 2`、`delivered=total`、`down_attempted`、`up_confirmed`、`released`、`cleanup_motion=false` |
| 真实事件分阶段 | 按实际按下/释放切分 XRecord：接近移动数、持按移动数分别等于回执；X 服务器时间戳扣除复核耗时后与计划时长同量级；持按轨迹离开过直线再回正；释放之后零新增输入 |
| 两端事件 | 按下点等于源中心，最后一个持按移动点和释放点等于目标中心 |
| 普通浮层遮挡（夹具 `obstructed`） | 停下，原地释放（释放点等于最后一个持按点），`effect` 为 `unknown`/`not_applied`，`released=true`、`cleanup_motion=false`，`drops=placements=0`，源行仍在 |
| 跨进程遮挡（同脚本另起 POPUP 盖住持按中段） | 同上；approach 与两端保持清晰，遮挡只落在持按曲线中段 |
| 第二个可接收输入的 DND 窗口（同客户端） | 分别盖住途中和目标：不再把两个图标都当反馈，停下、原地释放、零放置，随后恢复拖放成功 |
| 按下前取消 | 只发生接近移动，没有按下/释放，零放置 |
| 按下后取消 | 有一次按下，原地释放，释放点不在目标，零放置，回执 `released` |
| 按键已被按住 | 零输入拒绝，`effect=not_applied`，零放置 |
| 中断后恢复 | 紧接着一次正常拟人拖放成功，证明释放与清理到位 |
| CLI `do drag --human` | 源用 `--name` 行、目标用 `--to-name` 槽，回执与事件和 control 一致 |
| MCP `control_act` | 用 MCP 自己的观察目标，源行与目标槽分开锚定；全树 schema 禁裸坐标；`input_timing.seed` 上限与 `speed` 下限符合契约 |
| MCP `run_steps` / `save_workflow` / `run_workflow` | 内联步骤用行/槽两个定位器一次放置；保存后 `describe_workflow` 带回 `input_timing`；窗口移位后用 X11 `xwininfo` 与新的 AT-SPI 观察确认窗口和源/目标一起平移，再按名称定位一次放置 |
| CLI `aad run` 回放 | 保存的移位工作流先证明窗口与两端一起平移，再经 `step_input_timing` 回读一次放置 |
| 原生 `desktop.linux_atspi.drag@1` 工作流 | 一次快照后分别 find 源行和目标槽，把两个独立 target 交给 drag，回读 `outputs.drag.backend_result` 一次放置 |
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

`-SampleCount` 调整每个成功组次数（默认 5）；`-Only mcp-and-workflow` 只跑 MCP/CLI 移位回放
两组；`-Aad`、`-InputHelper` 指向其他构建。
脚本每次创建独立 XDG、租约、录制与配置目录，退出时结束自建进程并删除临时目录。
输出保留 `checks.ndjson`、`samples.ndjson`（逐次回包与 XRecord 轨迹）、`public-replies.ndjson`、
`environment.json`（版本与哈希）、`processes.log` 和 `summary.json`。

## 原发现改前/改后对照

原 `drag-evidence.zip` 的 `run.ps1` 是本发现的固定样本：`full` 跑 default、curve、curve_offset 各
5 次，再加 1 次异端点拒绝；`diagnostic` 两种曲线各 1 次。改前用固定提交 `1733e58c`，改后用
交付提交，各在工作区外解压一份、从对应源码目录运行 `run.ps1 -Build` 与 `run.ps1 diagnostic`。
**默认图标热点保持原样**；`curve_offset` 只作辅助对照，不能代替 `curve`。

期望：改前 default 5/5、curve 0/5（第三段提前释放，列表项仍在源列表）；改后 default 5/5、
curve 5/5（12 段走完、恰好一次放置），distinct 仍以 `CONTROL_INVALID_REQUEST` 拒绝且零输入。
逐次保留 control 回包、GTK 放置回执、XRecord 和 AT-SPI 回读，并记录两版二进制与 helper 哈希。

## 本轮状态

离线部分已就绪：脚本通过 `py_compile` 与无显示探针（探针用会失败的负例覆盖瞬时轨迹、删移动、
次序错乱、异地释放、释放后移动和二次按下）。`verify-x11-timed-drag.ps1 -BuildOnly` 编译 C++
测试并通过探针，`verify-x11-helper-protocol.ps1` 无显示通过，helper 构建通过。

真实 GUI 矩阵已在拟人打字交回独占桌面后串行执行，持有 `/tmp/aad-study-gui.lock`，
在独立 Xvfb `:118`、私有 D-Bus、xfwm4 和 GTK 3.24.38 上跑完，未触碰 `DISPLAY=:10`。

`verify-x11-timed-drag-gui.ps1 -SampleCount 5` 当轮按当时判据记录 **34 项检查全部通过、0 失败**
（`feat/x11-timed-drag@a0b1698`，helper `timed-drag-v1`）；其中移位回放两项判据有误，
见本节末的更正：

| 验证项 | 实测结果 |
| --- | --- |
| 默认直线 ×5 | 5/5 一次放置，12 段移动，每次一次按下一次释放 |
| 默认图标显式曲线 ×5 | 5/5 一次放置，11 点 path 的 12 段全部走完；X 服务器时间戳：移动到按下 2–3 ms、按下到首次持按移动 46–47 ms、持按相邻移动 61–82 ms；持按首末移动 771–798 ms，首次移动到释放 890–917 ms（新矩阵固定样本；原包 full 是另一组样本，见下表 1079–1227 ms） |
| `speed` 1/2、种子 42 各 ×5 | 10/10 一次放置，同种子计划与持按点序列逐项复现；完整动作跨度（首次移动到释放，含按下前后停顿）speed 1 首样本 726 ms（五次 687–726 ms）、speed 2 首样本 408 ms（五次 377–408 ms），按下至释放中位数 402/224 ms；两阶段运动跨度 speed 1 接近 216–217 ms、持按 231–234 ms，speed 2 接近 104–105 ms、持按 117–122 ms；速度 2 事件更少、时长更短 |
| 普通浮层、跨进程遮挡、第二个可输入 DND 窗口 | 停发、原地释放、零放置，随后恢复拖放成功 |
| 按下前后取消、按键已按住 | 零放置，回包后零新增输入，随后正常拖放成功 |
| CLI / control / MCP / 原生工作流 | 各入口一次放置，回执字段一致 |
| distinct 异端点 | `CONTROL.INVALID_REQUEST`，零输入 |

上一轮把 `mcp-replay` / `cli-replay` 也记为通过，但原始 `samples.ndjson` 显示这两次与保存时的
窗口和两端几何完全相同，移动请求没有生效；脚本当时用当前观察的中心作期望值，所以原位置回放
也会通过。本轮把两条回放路径的移动准备改成共享逻辑：移动前记录 X11 窗口几何和 AT-SPI 两端
几何，移动后用 `xwininfo` 与新的 AT-SPI 观察在有限时限内确认窗口平移、源和目标按同一偏移
移动，位置不变即失败，几何写入 `samples.ndjson`。

本轮还修了移动准备里的一处窗口识别竞态：`xdotool search --pid --name` 在夹具启动阶段可能先
返回 10×10 的 GDK leader 窗口，移动它不会移动拖拽窗口（`window did not move from
{'x': 40, 'y': 80, 'width': 10, 'height': 10}`）。现在由 GTK 夹具在 `xid` 命令里报告真实的
Gdk 客户窗口 XID，脚本再用独立 `xwininfo` 与 `xprop` 核对 PID、标题和 680×400 客户区，并要求
AT-SPI surface 与 X11 客户区是同一矩形；10×10 辅助窗口、他进程窗口和标题不符都在无显示探针
里作为拒绝负例。

GUI 交接后只补跑这两组（`verify-x11-timed-drag-gui.ps1 -Only mcp-and-workflow`），
`checks.ndjson` 为 `mcp-and-workflow: passed`，`summary.json` 为 passed 1 / failed 0。原始
`samples.ndjson` 记录：

| 回放 | 窗口 saved→after | 两端位移 | XRecord 按下 / 释放 | 结果 |
| --- | --- | --- | --- | --- |
| MCP `run_workflow` | (45,109) → (145,209)，Δ(100,100) | 源行 (90,278)→(190,378)，目标槽 (538,278)→(638,378) | (258,406) / (706,407)，分别是新观察的源/目标中心 | 一次放置，`seed=42`、`speed=1`，`{"drops":1,"placements":1,"source":0,"destination":true}` |
| CLI `aad run` | (45,109) → (65,249)，Δ(20,140) | 源行 (90,278)→(110,418)，目标槽 (538,278)→(558,418) | (178,446) / (626,447)，分别是新观察的源/目标中心 | 一次放置，`seed=42`、`speed=1`，同上 |

其余成功矩阵沿用上一轮同一产品二进制与 helper 的结果（`feat/x11-timed-drag@a0b1698`），本轮
未重跑；脚本新增的身份与 surface 校验由 `--probe` 的无显示负例覆盖。

本次受测版本按实际哈希记录：MCP/CLI 两组用的 `target/debug/aad` SHA-256 为
`78232e511bf5ddecb97ad8fca1b4c0c7a1c976b846a9e3f1cd9835d0352c7b22`，`x11_xtest_helper` 为
`3c540b5e01f69072e742c2a63e16f43f013e13957204df91c4ed217d17a9a695`；测试脚本
`verify_x11_timed_drag.py`、`verify-x11-decorated-input.py` 和 `x11_pointer_events.c` 的哈希
（`7a24ba7c…`、`d54bfb93…`、`96a27ea6…`）与交付提交一致。从 `a0b1698` 到交付提交只改了三份
测试脚本和本文档，`crates/` 与 `plugins/` 没有产品源码增量，所以沿用的矩阵结果仍对应同一产品
源码。之后按检查命令重编会得到不同的 `aad` 二进制哈希（构建非确定性），那份产物不是本次受测
二进制，也不影响本记录。

原 `drag-evidence.zip` 在工作区外用固定源码目录各跑一份 `run.ps1 -Build`（含 `full`）与
`run.ps1 diagnostic`，默认图标热点保持原样：

| 组 | 改前 `1733e58c` | 改后 `a0b1698` |
| --- | --- | --- |
| default | 5/5，195–198 ms | 5/5，208–211 ms |
| curve（默认图标） | **0/5**：第三段 `target_point_mismatch` 提前释放，行仍在源列表 (45,169) | **5/5**：12 段走完、一次放置，行移到目标槽 (493,169)，1079–1227 ms |
| curve_offset（辅助对照） | 5/5 | 5/5 |
| distinct | `CONTROL.INVALID_REQUEST`，0 按钮 | 同左 |
| diagnostic curve / curve_offset | 0/1、1/1 | 1/1、1/1 |

改后 curve 的 AT-SPI 回读为 `row_after.bounds.x=493`、`slot_after` 存在；改前 curve 为
`row_after.bounds.x=45`、`slot_after=null`、`placements=0`。所有 GUI 进程已结束，
`/tmp/aad-study-gui.lock` 无持有者。

原证据包 `run.ps1` 的 `param([switch]$Build)` 与脚本内 `$build` 变量在 PowerShell 7.6 下
大小写不敏感地冲突（`$build = (mktemp -d …)` 报 “Cannot convert String to SwitchParameter”）。
运行副本只把该局部变量改名为 `$buildDir`，构建命令、python 调用和判据不变，改前/改后两份
副本同一处理。

## 当前限制

拟人拖放的结论只在私有 Xvfb + xfwm4 + GTK 3.24.38 上成立。Qt 等其他工具包的拖拽图标、
窗口装饰差异与 Wayland 沿用首版设计，标 [待验证]。
中途失败不补发移动或按键去撤销拖放；起点停留阶段失败时释放可能被应用当成一次点击，
所以回包保持 `effect: unknown`。调用者以进度回执和应用真实状态为准，不自动重放。
