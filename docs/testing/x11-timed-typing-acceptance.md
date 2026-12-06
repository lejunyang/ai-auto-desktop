# X11 拟人打字真机验收

在独立的 Xvfb + D-Bus + GTK 会话里，用真实 X11 按键事件和独立 AT-SPI 回读验收 `type_text`
的拟人节奏与显式错字纠正。本页是可复跑的命令清单；结论与原始事件放在每轮的运行产物里，
`[待验证]` 表示尚未在真机跑过。

## 状态

- 离线实现与单元/契约测试已在分支 `feat/x11-timed-typing` 通过（见各提交说明）。
- 2026-12-06 在独占显示下串行完成真机 GTK 实收：默认、固定间隔、拟人三组全部通过。
  覆盖真实持按、非均匀间隔、纠错退格与最终全文、相邻框隔离、键表恢复、持按取消释放、
  短预算零按键，以及 120 字固定间隔 50 ms 的 30 秒成功用例。
  原始事件与回执在每组的 `checks.ndjson`、`gtk-owner.ndjson`、`gtk-sink.ndjson`、`environment.json`。

## 基线

| 项 | 值 |
| --- | --- |
| 分支 | `feat/x11-timed-typing` |
| 验收代码提交 | `4b44f8c`（`test(linux): pair timed typing events with this build's plan`），其上的 `8766b91` 修好选择读取 |
| 字段变更修复 | `96cd5d2`、`5f691e4`（`mutated` 事件按 `mutation_kind` 记录；选择区按 GTK 实际返回形状读取），`1d85375` 更新本页 |
| 打字规划器 | `TYPING_PLANNER_VERSION = 2`（`crates/aad-platform/src/input_timing.rs`） |
| helper 能力 | `timed-typing-v1`、`timed-typing-correction-v1` |
| CLI | `aad 0.0.10` |

规划器 v2 对 `AaLLoo!!, .? Zz` 的固定样本（`osdk exec -- cargo test -p aad-platform fixed_typo_samples_cover_hit_miss_and_disabled -- --nocapture`）：

| seed | `typo_correction` | 结果 |
| --- | --- | --- |
| 18 | `true` | 命中：第 5 位 `o→i`，随后退格并补 `o`，17 笔 |
| 42 | `true` | 未命中：15 笔，无纠错 |
| 18 | `false` | 关闭：15 笔，无额外笔 |

## 构建

在仓库根目录用 pwsh7 执行（helper 构建脚本本身是 bash，交给 `bash` 运行）：

```powershell
bash plugins/linux_atspi/build_x11_xtest_helper.sh
osdk exec -- cargo build --locked -p aad-cli --bin aad
osdk exec -- cargo build --locked -p aad-platform --example typing_plan
```

`--example typing_plan` 只用于验收：它打印本版本 `plan_typing` 产出的计划，Python 脚本拿它配对真实事件，
不复制规划算法。

产物与哈希（构建后重新核对。`environment.json` 只写入 `aad` 与 helper 的 SHA256；
`typing_plan` 的 SHA256 记在下文「本轮核对」的按构建哈希表和各次运行的环境记录里，
`environment.json` 中的 `plan_probe` 只有路径、不含哈希）：

```powershell
Get-FileHash plugins/linux_atspi/.build/x11_xtest_helper, target/debug/aad, target/debug/examples/typing_plan -Algorithm SHA256
plugins/linux_atspi/.build/x11_xtest_helper describe
target/debug/aad --version
```

`describe` 的 `features` 必须同时含 `timed-typing-v1` 与 `timed-typing-correction-v1`；
缺失时拟人分支在派发前返回 `DRIVER.ACTION_UNSUPPORTED`，不会降级成固定间隔。

### 本轮核对

`aad` 与 helper 在 `feat/x11-timed-typing@4b44f8c` 上构建，`typing_plan` 在 `@91ad529` 重建；
三次构建的源码相同（`crates/`、`plugins/` 在 `28fc6e7..91ad529` 无改动）。重建后哈希会变，以实际构建为准：

| 产物 | sha256 |
| --- | --- |
| `plugins/linux_atspi/.build/x11_xtest_helper` | `e28509eb3a82a9d9e974099ad45f018cd18c00a0ec1e2ccc48657d4de0aaedff` |
| `target/debug/aad` | `3d3efc89f5b65b64ca53f544a4d320dbd21c138dbb9ff5e333349a0942e8ae42` |
| `target/debug/examples/typing_plan` | `301b43cb39ce449c63cfecaff5bf29a22d6d7f7f44b56fd97448d85c2ad7e626` |

- `aad --version` → `aad 0.0.10`
- `x11_xtest_helper describe` 的 `features` 含 `timed-typing-v1`、`timed-typing-correction-v1`
- `aad do type-text --help` 列出 `--mode`、`--interval-ms`、`--human`、`--speed`、`--seed`、`--typo-correction`

公开入口契约测试（离线，全部通过）：

| crate | 过滤 | 结果 |
| --- | --- | --- |
| aad-cli | `type_text_interval_is_an_explicit_bounded_action_option` | 1 passed |
| aad-control | `fixed_type_interval_is_opt_in_and_rejected_before_an_unsupported_provider_dispatches` | 1 passed |
| aad-control | `ordinary_text_and_key_actions_cannot_bypass_the_secret_grant` | 1 passed |
| aad-linux | `explicit_keys_typing_selects_its_backend_and_refuses_invalid_modes_before_capture` | 1 passed |
| aad-mcp | `type_interval_contract_matches_immediate_and_saved_action_schemas` | 1 passed |
| aad-mcp | `nested_selectors_cannot_smuggle_in_a_coordinate` | 1 passed |
| aad-mcp | `coordinate_guard_reaches_deep_schema_branches` | 1 passed |

全量：`cargo test --locked -p aad-cli -p aad-control -p aad-linux -p aad-mcp -p aad-platform`
→ 549 passed / 0 failed / 42 ignored（含 `cargo fmt --all --check` 与 `cargo check --workspace --exclude aad-gui --all-targets`）。
一次高负载（load average ≈26，64 核）并行运行时，
`aad-control` 的 `admission_tests::close_*` 两项因 2 s 忙等截止超时失败；单独运行与随后同一命令重跑均全通过，
属既有测试在重负载下的调度敏感，与本次改动无关。

字段变更回调的离线负例（不需要显示）：

```powershell
/usr/bin/python3 tests/linux/verify_x11_element_focus.py self-test
```

它验证 `mutated` 事件按 `mutation_kind` 记录 caret/选区，并验证原来的 `event("mutated", kind=...)`
参数冲突仍然抛错；`timed-pairing-self-test` 在拟人组里也会调用同一个检查。

## 显示会话交接

- 共享锁：`/tmp/aad-study-gui.lock`。**锁空闲不代表交接**，必须收到上级明确“滚轮验收结束、显示释放”的通知。
- 取得锁后串行运行；同一时间只允许一个 GUI 实测。
- 禁止 `DISPLAY=:10`。脚本在私有会话里断言 `DISPLAY != ":10"`，且 `DISPLAY`/`XAUTHORITY`/`DBUS_SESSION_BUS_ADDRESS`
  都与调用者不同。
- 结束时释放锁、退出所有 fixture 与 MCP/control 进程，并通知上级。

## 运行

脚本为 `tests/linux/verify_x11_type_interval.py`，用 `/usr/bin/python3` 运行（PATH 上的 `python3` 是
osdk 垫片，缺 GTK `gi`）。三组串行跑，先默认与固定间隔对照，再拟人；输出目录不能预先存在。
默认组与固定组不自行取锁，先确认独占显示，或用 `flock /tmp/aad-study-gui.lock` 包住命令：

```powershell
# 默认组，第一次跑作为基线
/usr/bin/python3 tests/linux/verify_x11_type_interval.py target/debug/aad plugins/linux_atspi/.build/x11_xtest_helper target/typing-acceptance/default --group default

# 默认组复跑并与基线对照；--compare-default 只能配 default 组
/usr/bin/python3 tests/linux/verify_x11_type_interval.py target/debug/aad plugins/linux_atspi/.build/x11_xtest_helper target/typing-acceptance/default-check --group default --compare-default target/typing-acceptance/default/checks.ndjson

# 固定间隔组
/usr/bin/python3 tests/linux/verify_x11_type_interval.py target/debug/aad plugins/linux_atspi/.build/x11_xtest_helper target/typing-acceptance/fixed --group fixed

# 拟人组：脚本自行取 flock，--plan-probe 必填
/usr/bin/python3 tests/linux/verify_x11_type_interval.py target/debug/aad plugins/linux_atspi/.build/x11_xtest_helper target/typing-acceptance/timed --group timed --plan-probe target/debug/examples/typing_plan
```

`--group timed` 会先取 `/tmp/aad-study-gui.lock`（`flock` 非阻塞），被占用即退出并提示“显示未交接”。
仅在确认没有其他 GUI 运行时才用 `--no-lock`。脚本为每组写 `environment.json`（分支、提交、是否脏、
`aad`/helper 的 sha256、版本、`describe`、调用者 `DISPLAY`、`plan_probe` 路径），以及 `checks.ndjson`、`mcp.ndjson`、
`gtk-owner.ndjson`、`gtk-sink.ndjson`、`diagnostics.log`。`environment.json` 不含 `typing_plan` 的哈希；
该哈希记在上文「本轮核对」的按构建哈希表和下文各次运行的环境记录里。

## 拟人组覆盖

| 用例 | 验收点 |
| --- | --- |
| `timed-pairing-self-test` | 配对检查对固定节奏、停在最长计划间隔的固定节奏（带一次抖动）、两档速度各自的近固定节奏（seed 42 speed 1 的 110 ms 持按 / 300 ms 间隔带一次 306；speed 2 的 55 ms / 150 ms 带一次 156）、持按/间隔偏离、缺 trigger、抬起后才 trigger、物理释放后才 trigger、释放后才取消都判失败；并离线验证 `mutated` 事件按 `mutation_kind` 记录、原来的 `event("mutated", kind=...)` 参数冲突仍然失败。可用 `/usr/bin/python3 tests/linux/verify_x11_type_interval.py self-test` 离线运行 |
| `timed-surfaces` | CLI `--help` 与 MCP `control_act` schema 同时暴露固定与拟人两种形状 |
| `timed-public-{cli,control,mcp,steps,saved,recipe}` | 六个公开入口一致：seed 42 未命中时 15 笔、`typo_correction.reason=not_planned`、最终全文正确 |
| `timed-typo-hit` | seed 18 命中：出现计划里的错键、一次 `BackSpace`、补回正字，最终全文等于请求 |
| `timed-typo-off` | seed 18 关闭：零 `BackSpace`，最终全文正确 |
| `timed-unicode` | 中文样本走 Unicode 通道，节奏与最终全文正确 |
| `timed-defaults` | `input_timing:{}` 用 speed 1 和自动 seed；用回执 seed 重跑得到同一计划 |
| `timed-speed` / `timed-repeat` | speed 1 与 2 的计划时长、持按、间隔方向正确；同 seed 计划逐字段一致 |
| `timed-correction-{caret,selection,text}` | 错字后移动插入点/产生选区/改正文：字段确实变更并写入一条 `mutated` 事件（`mutation_kind` 指名是哪一项、发生在错键抬起之后且其后不再派发按键），退格前停发，字段保留错字，回执 `CORRECTION_PROOF_FAILED` |
| `timed-correction-sibling` | 错字后同窗切到相邻框：退格前停发，`UNKNOWN_EFFECT`+`focused_element_changed`，相邻框零新字符 |
| `timed-focus-hold-{sink,sibling}` | 持按期间跨窗/同窗失焦：`focus_trigger` 记录时 `XQueryKeymap` 证明该键仍按住，立即释放，已派发笔保留，键表恢复，trigger 在按下与抬起之间 |
| `timed-cancel-hold` | 持按中取消：发送取消前 `XQueryKeymap` 证明该键仍按住，`DRIVER.CANCELLED`，释放已确认，字段为已派发前缀 |
| `timed-budget` | 700 ms 短预算：首笔前 `DRIVER.TIMEOUT`，`dispatch_started=false`，零按键 |
| `timed-saved-moved` | 保存后移动窗口，回放重新观察定位并成功 |

每笔断言（GTK 原始事件）：非 Shift 键 down→up 成对；GTK 实测持按落在本版本计划持按 ±20 ms；
相邻按下不早于计划间隔（确认开销只会顺延），且实际间隔与计划间隔的 Pearson 相关 ≥ 0.7。
只查下限或最大-最小差会被“停在最长计划间隔、带一次抖动”的固定节奏绕过，所以改查两列是否同步变化。
持按失焦的 `focus_trigger` 还带 `key_held`（切焦瞬间 `XQueryKeymap` 的查询结果），必须为 `true`；
只看 GTK 回调顺序无法排除主循环延迟到物理抬起之后才处理按下事件。
回执断言（helper 汇总值）：`measured_hold_ms`/`measured_gap_ms` 与 GTK 事件一致（±25 ms），
`measured_hold_ms.min >= 40`；两类证据分别来自 GTK 事件和 helper 回包，不能互相替代。
任一用例通过后若 `diagnostics.log` 出现 `Traceback`，该用例判失败，夹具自身异常不算 PASS。

其余真实事件断言：`actual_ms >= planned_ms`；`held_released=true`；结束后 `XQueryKeymap` 无按住键、
`XGetKeyboardMapping` 与动作前一致；相邻框和另一进程不得出现 `text` 事件。
`measured_hold_ms.min >= 40` 是 helper 回包里的汇总值，不是 GTK 每笔事件的独立测量；
GTK 逐笔持按与计划的对照由上面的 ±20 ms 断言负责。

固定间隔组的 `fixed-120-characters`（120 字、间隔 50 ms、30 s）与默认超时用例继续作为
“固定间隔 30 秒成功、默认对照”的回归；拟人组不改动它们。

## 本轮真机结果（2026-12-06）

独占 `/tmp/aad-study-gui.lock`、独立 Xvfb/D-Bus/GTK、串行运行，调用者 `DISPLAY=:10.0` 未进入私有会话。

| 组 | 结果 |
| --- | --- |
| default | 12 通过；与基线复跑对照 keys 中位 7.0→7.0 ms、unicode 6.0→6.0 ms |
| fixed | 39 通过，含 `fixed-120-characters`、`fixed-34/35-characters-9500ms`、预算与取消恢复、延迟确认 |
| timed | 28 通过，含配对自检、六个公开入口、seed 18 命中/关闭、seed 42 未命中、两档速度、纠错四例、持按失焦两例、持按取消、短预算、保存移位回放 |

拟人组样本实测（seed 42，speed 1）：持按约 95–140 ms，相邻按下间隔约 151–289 ms；
speed 2 时计划时长 3299→1653 ms、间隔中位 236→119 ms；seed 18 命中时错键为计划里的 `i`，
退格后补回 `o`，最终全文等于 `AaLLoo!!, .? Zz`。

### 字段变更修复后的重跑（2026-12-06 15:13 CST）

`96cd5d2`/`5f691e4` 之前，夹具在 GTK key-release 回调里抛
`TypeError: event() got multiple values for argument 'kind'`：字段已经改掉，但 `gtk-owner.ndjson`
没有 `mutated`，三个纠错用例仍按文本前缀报 PASS。修复后在同一独占显示、独立 Xvfb/D-Bus/GTK 串行重跑
`--group timed`，28 项通过、`checks.ndjson` 零 failure、`diagnostics.log` 零 Traceback。

- `timed-correction-caret`：`mutated` 的 `mutation_kind=caret`，`caret=5`、无选区；错键 `i` 抬起后记录，之后无新按键。
- `timed-correction-selection`：`mutation_kind=selection`，选区 `(0, 6)`。
- `timed-correction-text`：`mutation_kind=text`，`caret=0`（GTK `set_text` 重置插入点），字段为 `AaLLoi!`。
- 三例都在 `BackSpace` 前停发，目标保留错字、相邻框零新字符、键表复原；`timed-correction-sibling` 同窗切焦同样停发。
- 运行环境：提交 `5f691e4`、`worktree_dirty=false`、`aad 41cebd6d…`、helper `e28509eb…`、`typing_plan fcfd673e…`、调用者 `DISPLAY=:10.0`。
  原始事件与回执在 `T19/timed`（失败原件保留在 `T19/timed-fix1`）。

同一轮首次尝试出现两处失败，随后同构建重跑均通过：

- `timed-defaults` 第 14 笔 GTK 实测持按 278 ms（计划 125 ms），超出 ±20 ms 容差。
- `timed-public-control` 第 5/15 笔报 `text_stroke_unconfirmed`。

这两项首次尝试没有留下当时的负载值。

另一次高负载（load average ≈7–10，同时有其它构建）下 `timed-repeat` 在第 11/15 笔报
`DRIVER.UNKNOWN_EFFECT`/`helper_code=text_stroke_unconfirmed`：客户端在 250 ms 确认窗口内没有回应按键抬起，
helper 按设计停发并已释放（`delivered=11`、`held_released=true`）。同一构建、同一命令重跑全通过。

持按超差发生在按键按住阶段，确认超时发生在按键抬起之后，两者是不同阶段的事实；现有记录没有建立共同原因。
两次失败都偶发且同构建重跑通过，负载可能相关，具体原因待定位。原失败原件与上述负载值保留。

### 固定节奏与持按失焦的加强断言（2026-12-06 15:33 CST）

独立评审指出两处验收仍可被绕过，已离线修好并在独占显示上串行重跑：

- 间隔检查原为“不低于计划 + 最大最小差 ≥ 5 ms”。固定节奏停在最长计划间隔、再带一次抖动即可通过。
  现改为实际间隔与计划间隔的 Pearson 相关 ≥ 0.7。离线负例直接用本版本 seed 42 的逐笔计划：
  speed 1 的 110 ms 持按 / 300 ms 间隔（一次 306）、speed 2 的 55 ms / 150 ms（一次 156），
  两者都落在持按 ±20 ms 内且不低于任何计划间隔，只有“间隔是否跟随计划”能拒绝它们。
  用上一轮 `timed` 的原始 `checks.ndjson` 复算，13 个样本的相关均约 0.9997，阈值不会误伤。
- 持按失焦原只比较 GTK 回调顺序；主循环若延迟处理，`down→changed→up` 的顺序仍成立，但切焦已发生在物理抬起之后。
  现在夹具在切焦时查询 `XQueryKeymap` 并把 `key_held` 写进 `focus_trigger`；持按取消在发送取消前也要求键仍在按下集合里。
  离线负例保留“物理已释放但 GTK 仍给出 down→trigger→up”的样本，必须按 `key_held=false` 判失败。

重跑结果：`--group timed` 28 项通过、`checks.ndjson` 零 failure、`diagnostics.log` 零 Traceback。
`timed-focus-hold-{sink,sibling}` 的 `focus_trigger` 均记录 `key_held=true`，trigger 落在该键按下与抬起之间；
`timed-cancel-hold` 发送取消时 `XQueryKeymap` 含目标键（keycode 38）与 Shift（50），释放后无按键。
近固定负例在 `timed-pairing-self-test` 中按“间隔不跟随计划”判失败；GTK 逐笔持按仍落在计划 ±20 ms。

运行环境：提交 `91ad529`、`worktree_dirty=false`、`aad 3d3efc89…`、helper `e28509eb…`、
`typing_plan 301b43cb…`、调用者 `DISPLAY=:10.0`，私有 Xvfb/D-Bus/GTK 串行，未进入 `:10`。
原始事件与回执在 `T17/timed-negatives`。其余六入口、seed、退格、预算与固定间隔证据沿用上一轮。

## 暂缓裁决项

- `#2699` 沿原暂缓裁决：本页单列实际写入文本与取消/超时回包语义，不改变既有裁决。
  取消回包 `DRIVER.CANCELLED`，超时回包 `DRIVER.TIMEOUT`（首笔前 `dispatch_started=false`，
  途中为部分派发并带 `input_progress`）；两者都不撤销已写入文字。
  复核读取失败保留原取消/超时/失焦错误，只有成功读回的状态才按正文、插入点或选区不匹配报告
  `mutation_kind`。

## 失败处理

先缩到最小用例复现，再沿原修改项修复；修复后重跑受影响的组。已通过的组保留原始事件与回执。
新增或修复的自动化回归在对应提交里运行并记录命令与结果。
