# X11 分步滚轮 GTK 验收

2026-12-05 在独立 Xvfb `:118`、私有 D-Bus 和 GTK 3.24.38 中验证。
主干对照来自精确 `main@115686f`，验收运行基于合并后的 `feat/x11-timed-scroll@d52ea56` 及验收脚本修订。
运行版本包含该主干提交及既有单击与固定字间隔集成。最终完整验收为 33 项通过、0 失败。

复用 2026-11-27 原始双列表夹具：各 80 行、24 px 固定单元格，目标列表从第 1 行开始，对照列表从第 24 行开始。
事件由目标应用的 `scroll-event` 记录；GTK 默认处理器实际滚动列表。验收从应用主循环独立回读首行与滚动偏移。
收到的事件同时保留 X11 毫秒时间戳和 GTK 单调接收时间，回执只用于核对计划与派发进度。

| 验证 | 结果 |
| --- | --- |
| 精确主干默认滚轮 | 5/5 各收到向下 3 档，档间 2–3 ms；目标首行 1→6，对照第 24 行不动 |
| 合并后的默认滚轮 | 同样 5/5，方向、档数、滚动偏移与主干对照一致 |
| 速度 1/2 与种子 42 | 各 5/5 完整三档，最终偏移一致；同种子计划逐项相同，种子 43 产生不同计划 |
| 四方向 | 向上单档和向下、向左、向右三档的方向、档数、相应滚动轴独立回读一致 |
| 公开入口 | CLI、control、MCP、内联步骤、MCP 保存回放和 CLI 回放收到相同方向与档数 |
| 移位回放 | 保存后交换两列表的位置；重新观察、按原容器名称定位，目标滚动且对照列表不动 |
| 旧引用与短预算 | 拒绝派发，两个列表和事件数保持不变 |
| 取消、跨窗遮挡、同窗兄弟覆盖、禁用、移位 | 各在第一档后停发，对照列表零事件；`delivered=attempted=1`，释放确认，之后无新增档。取消为 `DRIVER.CANCELLED`；跨窗遮挡为 `DRIVER.UNKNOWN_EFFECT` 且 helper 原因为 `target_point_mismatch`；同窗覆盖为 `DRIVER.POINT_NOT_PROVEN`；禁用和移位为 `DRIVER.STALE_SNAPSHOT`，均排除自然超时 |
| 30 档请求 | 最终样本在 7 秒动作上限内实收 5 档后 `DRIVER.TIMEOUT`；`delivered=attempted=5`、`total=30`、`released=true`、`effect=unknown` |
| 横向释放回执 | 左右事件和效果均回读成功；按钮 6/7 的 `released=false`，符合缺少状态掩码的约定 |
| MCP schema | 实际 `tools/list` 全树检查通过，无禁用坐标属性 |

## 实收时序

速度缩放规划器的档间等待。每档等待结束后再全量证明目标，复核暂停会加入实际档间。
此版本每次验证都采集 AT-SPI 树并检查容器身份、输入状态、几何与命中。
[逐档目标证明](../../crates/aad-linux/src/atspi/timed_scroll.rs)中的 `dispatch_timed_scroll` 闭包
保留原观察授权，并展开完整窗口检查兄弟控件的遮挡；
[helper 的档间等待与复核](../../plugins/linux_atspi/x11_timed_scroll.hpp)在每次完整释放之后计时，复核延迟不会导致后续档集中补发。

| 方法，各速度 5 次三档 | 默认档间中位数 | 速度 1 | 速度 2 |
| --- | ---: | ---: | ---: |
| 先速度 1、再速度 2 | 2 ms | 863 ms | 972 ms |
| 交替速度 1/2，最终验收 | 2 ms | 1148 ms | 1200 ms |

原始总档间出现速度排序反转，全量复核占实际档间的主要部分。最终 control 入口的完整滚动样本中，每档复核为 670–1591 ms。
GTK 单调接收时间扣除回执记录的下一档 `check_ms` 后，档间中位数为速度 1 的 33.58 ms 和速度 2 的 17.84 ms。
这个差值用于核对等待与调度，原始总档间继续单独记录。
种子 42 的速度 1 计划为 `[32, 33]` ms，速度 2 为 `[16, 17]` ms；两种速度各五次分别验证完整计划复现，并逐项核对四舍五入缩放。
[验收脚本](../../tests/linux/verify_x11_timed_scroll.py)用交替样本的 GTK 接收间隔扣除下一档复核耗时，再比较配对差值的中位数，速度 2 必须更短。
GDK 时间戳和 GTK 接收间隔分别减去计划等待及下一档复核暂停，均要求残差在 -3 至 10 ms。
下界覆盖整数毫秒量化，上界额外允许 7 ms 的 1 ms 握手轮询及 X/GTK 调度；10 ms 小于两种速度最短 12 ms 的计划差，超出即失败。
最终 GTK 残差实测为 0.58–1.87 ms。计划、派发、GTK 接收和复核耗时分别保存，速度排序失败会退出非零并记录失败摘要。

30 档请求的最终样本末个完整派发时点为 helper 开始后 5925 ms。下一档复核超时后，剩余档未补发。
较早样本只完成 3 档，另一次完成 6 档；预算内完成数量随复核耗时变化。
调用者应重新观察列表的真实状态，再决定后续动作。
[动作时限与清理预算](../../crates/aad-linux/src/atspi/timed_scroll.rs)规定 7 秒上限和 250 ms 清理余量，
[helper 调用边界](../../crates/aad-linux/src/atspi/linux/timed_scroll.rs)从有效预算中扣除清理余量，并在派发前检查计划等待与准备时间。

## 复现

安装项目声明的 osdk 工具链，准备 GTK 3、PyGObject、Xvfb、D-Bus、xfwm4、xdotool 及 X11/XTest 开发包。
使用 PowerShell 7，从仓库根目录运行：

```powershell
osdk exec -- cargo build --locked -p aad-cli
pwsh -NoProfile -File tests/linux/verify-x11-helper-protocol.ps1 -BuildDirectory target/t8-helper
pwsh -NoProfile -File tests/linux/verify-x11-timed-scroll.ps1 -Output "$env:OMEM_ARTIFACTS/T8/GTK" -InputHelper target/t8-helper/x11_xtest_helper
/usr/bin/python3 -m unittest discover -s tests/linux -p test_x11_scroll_acceptance.py
```

默认主干对照使用从 `115686f` 构建的 CLI 和 helper，给同一脚本传 `-Aad`、`-InputHelper` 和 `-Baseline`。
脚本使用独占 `/tmp/aad-study-gui.lock`，避免与其他 GUI 实测同时运行。
每次创建独立 XDG、租约、录制与配置目录；退出时结束自建进程，释放 GUI 锁并删除临时目录。
输出保留事件、公共入口回包、各用例前后列表状态、二进制 SHA-256、helper 能力、摘要及默认/两档速度的前后截图。

用户指定的 `bash -lc` 检查通过：格式与 workspace 编译通过；受影响的五个 crate 测试 541 通过、0 失败、42 忽略。
`verify-x11-helper-protocol.ps1` 通过，包含合并后的能力列表、无显示握手和重复能力检查。
[验收负向检查](../../tests/linux/test_x11_scroll_acceptance.py)的 5 个测试通过，覆盖错误首行、两速度计划不复现、缩放错误、接收速度排序失败和失败时清除上轮通过计数。

## 当前版本限制

当前每档全量复核，档数较多时会在动作时限内只完成部分派发。请求 30 档不保证完成 30 档，调用者须以进度回执和应用状态为准。
同一进程、同一窗口的两个列表可以交换位置，窗口身份和指针位置检查无法区分原容器与相邻列表。
改变复核策略前，须明确每组档数、组内目标变化的误滚风险，并继续验证同窗命中、容器状态、取消与部分派发回执。
