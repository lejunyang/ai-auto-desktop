# X11 拟人打字真机验收

在独立的 Xvfb + D-Bus + GTK 会话里，用真实 X11 按键事件和独立 AT-SPI 回读验收 `type_text`
的拟人节奏与显式错字纠正。本页是可复跑的命令清单；结论与原始事件放在每轮的运行产物里，
`[待验证]` 表示尚未在真机跑过。

## 状态

- 离线实现与单元/契约测试已在分支 `feat/x11-timed-typing` 通过（见各提交说明）。
- 真机 GTK 实收尚未运行：GUI 显示会话当前交给滚轮验收，按交办要求等待上级明确释放后才执行。
  `[待验证] 拟人持按、非均匀间隔、纠错退格与最终全文、相邻框隔离、键表恢复、取消释放。`

## 基线

| 项 | 值 |
| --- | --- |
| 分支 | `feat/x11-timed-typing` |
| 基线提交 | `58af0d2`（`test(linux): avoid executable fixture races in input protocols`） |
| 打字规划器 | `TYPING_PLANNER_VERSION = 2`（`crates/aad-platform/src/input_timing.rs`） |
| helper 能力 | `timed-typing-v1`、`timed-typing-correction-v1` |
| CLI | `aad 0.0.10` |

规划器 v2 对 `AaLLoo!!, .? Zz` 的固定样本（`cargo test -p aad-platform fixed_typo_samples_cover_hit_miss_and_disabled -- --nocapture`）：

| seed | `typo_correction` | 结果 |
| --- | --- | --- |
| 18 | `true` | 命中：第 5 位 `o→i`，随后退格并补 `o`，17 笔 |
| 42 | `true` | 未命中：15 笔，无纠错 |
| 18 | `false` | 关闭：15 笔，无额外笔 |

## 构建

在仓库根目录执行（Linux）：

```sh
plugins/linux_atspi/build_x11_xtest_helper.sh
osdk exec -- cargo build --locked -p aad-cli
```

产物与哈希（构建后重新核对，`sha256sum` 应写入 `environment.json`）：

```sh
sha256sum plugins/linux_atspi/.build/x11_xtest_helper target/debug/aad
plugins/linux_atspi/.build/x11_xtest_helper describe
target/debug/aad --version
```

`describe` 的 `features` 必须同时含 `timed-typing-v1` 与 `timed-typing-correction-v1`；
缺失时拟人分支在派发前返回 `DRIVER.ACTION_UNSUPPORTED`，不会降级成固定间隔。

## 显示会话交接

- 共享锁：`/tmp/aad-study-gui.lock`。**锁空闲不代表交接**，必须收到上级明确“滚轮验收结束、显示释放”的通知。
- 取得锁后串行运行；同一时间只允许一个 GUI 实测。
- 禁止 `DISPLAY=:10`。脚本在私有会话里断言 `DISPLAY != ":10"`，且 `DISPLAY`/`XAUTHORITY`/`DBUS_SESSION_BUS_ADDRESS`
  都与调用者不同。
- 结束时释放锁、退出所有 fixture 与 MCP/control 进程，并通知上级。

## 运行

脚本为 `tests/linux/verify_x11_type_interval.py`。三组串行跑，先默认与固定间隔对照，再拟人：

```sh
python3 tests/linux/verify_x11_type_interval.py target/debug/aad \
  plugins/linux_atspi/.build/x11_xtest_helper \
  target/typing-acceptance/default --group default

python3 tests/linux/verify_x11_type_interval.py target/debug/aad \
  plugins/linux_atspi/.build/x11_xtest_helper \
  target/typing-acceptance/fixed --group fixed \
  --compare-default target/typing-acceptance/default/checks.ndjson

python3 tests/linux/verify_x11_type_interval.py target/debug/aad \
  plugins/linux_atspi/.build/x11_xtest_helper \
  target/typing-acceptance/timed --group timed
```

`--group timed` 会先取 `/tmp/aad-study-gui.lock`（`flock` 非阻塞），被占用即退出并提示“显示未交接”。
仅在确认没有其他 GUI 运行时才用 `--no-lock`。脚本为每组写 `environment.json`（分支、提交、是否脏、
`aad`/helper 的 sha256、版本、`describe`、调用者 `DISPLAY`），以及 `checks.ndjson`、`mcp.ndjson`、
`gtk-owner.ndjson`、`gtk-sink.ndjson`、`diagnostics.log`。

## 拟人组覆盖

| 用例 | 验收点 |
| --- | --- |
| `timed-public-{cli,control,mcp,steps,saved,recipe}` | 六个公开入口一致：seed 42 未命中时 15 笔、`typo_correction.reason=not_planned`、最终全文正确 |
| `timed-typo-hit` | seed 18 命中：出现错键 `i`、一次 `BackSpace`、补回 `o`，最终全文等于请求 |
| `timed-typo-off` | seed 18 关闭：零 `BackSpace`，最终全文正确 |
| `timed-unicode` | 中文样本走 Unicode 通道，节奏与最终全文正确 |
| `timed-defaults` | `input_timing:{}` 用 speed 1 和自动 seed；用回执 seed 重跑得到同一计划 |
| `timed-speed` / `timed-repeat` | speed 1 与 2 的计划时长、持按、间隔方向正确；同 seed 计划逐字段一致 |
| `timed-correction-{caret,selection,text}` | 错字后移动插入点/产生选区/改正文：退格前停发，字段保留错字，回执 `CORRECTION_PROOF_FAILED` |
| `timed-correction-sibling` | 错字后同窗切到相邻框：退格前停发，`UNKNOWN_EFFECT`+`focused_element_changed`，相邻框零新字符 |
| `timed-focus-hold-{sink,sibling}` | 持按期间跨窗/同窗失焦：立即释放，已派发笔保留，键表恢复 |
| `timed-cancel-hold` | 持按中取消：`DRIVER.CANCELLED`，释放已确认，字段为已派发前缀 |
| `timed-budget` | 700 ms 短预算：首笔前 `DRIVER.TIMEOUT`，`dispatch_started=false`，零按键 |
| `timed-saved-moved` | 保存后移动窗口，回放重新观察定位并成功 |

真实事件断言：非 Shift 键按 down→up 成对；每笔实测持按非近零（`measured_hold_ms.min >= 40`），
落在计划持按附近；`actual_ms >= planned_ms`；`held_released=true`；结束后 `XQueryKeymap` 无按住键、
`XGetKeyboardMapping` 与动作前一致。相邻框和另一进程不得出现 `text` 事件。

固定间隔组的 `fixed-120-characters`（120 字、间隔 50 ms、30 s）与默认超时用例继续作为
“固定间隔 30 秒成功、默认对照”的回归；拟人组不改动它们。

## 暂缓裁决项

- `#2699` 沿原暂缓裁决：本页单列实际写入文本与取消/超时回包语义，不改变既有裁决。
  取消回包 `DRIVER.CANCELLED`，超时回包 `DRIVER.TIMEOUT`（首笔前 `dispatch_started=false`，
  途中为部分派发并带 `input_progress`）；两者都不撤销已写入文字。

## 失败处理

先缩到最小用例复现，再沿原修改项修复；修复后重跑受影响的组。已通过的组保留原始事件与回执。
新增或修复的自动化回归在对应提交里运行并记录命令与结果。
