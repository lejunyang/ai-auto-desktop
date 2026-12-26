# 浏览器任务录制：给 AI 编写 skill 的操作证据

`aad browser-record` 记录选定页面中的操作、关键元素与状态变化、网络请求和关键截图，结束后生成简短的 `walkthrough.md`。它独立于 Windows UIA，不需要先启动桌面 `watch`。可以由 AAD 自动启动浏览器、开启 CDP 并录制，也可以附加到已开启 CDP 的指定页面。

**网络默认不脱敏。** 默认保留采集到的 URL 参数、请求头（包括 Cookie/Authorization）、请求体及响应体原值。只有显式传入 `--redact-network` 才过滤常见敏感字段。正文大小限制、静态资源过滤和重复请求归并是体积策略，与脱敏开关独立。

## 开始录制

直接启动并录制，不必手动传浏览器调试参数、查端口或复制 page ID。以下为 PowerShell 示例：

```powershell
# 新 profile：适合从未登录状态记录完整登录流程。
aad browser record start --browser edge --url 'https://example.com/login' --out ./login-recording

# 可复用的工作 profile：第一次创建，以后使用相同目录保留登录状态。
aad browser record start --browser chrome --profile-dir ./browser-profile `
  --url 'https://example.com' --out ./task-recording

# 只有一个已有 profile 时，不必填写 ID。
aad browser record start --browser edge --existing-profile --url 'https://example.com' --out ./login-copy-recording

# 查看多个已有 profile 的目录 ID 和显示名称，再明确选择。
aad browser record profiles --browser edge
# 需要知道整个资料目录有没有被浏览器占用时再查。
aad browser record profiles --browser edge --include-running
aad browser record start --browser edge --existing-profile 'Profile 1' `
  --url 'https://example.com' --out ./work-recording

# 被占用时默认保留原窗口。保存所有窗口里的工作、确认同意关闭后才能加此参数。
aad browser record start --browser edge --existing-profile 'Profile 1' --kill-browser `
  --url 'https://example.com' --out ./restart-recording
```

`--browser` 只选择 Edge、Chrome、Brave，不再接受 `*-login` 后缀。`--existing-profile [ID]` 独立选择日常已有 profile：不填 ID 且只有一个时自动选择；有多个时列出候选并报错；没有时也报错，不会退回新 profile 或猜测 `Default`。ID 是 `Default`、`Profile 1` 等目录名，不是可能重复的显示名称。`--profile-source <user-data-dir>` 可以覆盖日常资料来源，`profiles` 和 `start` 使用相同参数。

`--include-running` 在列表顶层增加 `occupancy`，同一资料根下的所有 profile 共用这个结果。`aad-browser --profiles` 也支持该选项，MCP 用 `browser_profiles({"browser":"chrome","include_running":true})` 查询浏览器的日常资料根。默认只列资料，不查询进程。`browser_status` 仍只报告当前会话的配置和归属。

| `occupancy.status` | 含义 |
| --- | --- |
| `occupied` | 确认有浏览器使用该资料根，`owner_pids` 列出核实过的进程号。 |
| `not_detected` | 未检出占用。它不能保证这时可以启动或复制。 |
| `unknown` | 进程信息无法核实，或存在可能残留的锁、端口文件。 |

`sampled_at_ms` 是采样时的 Unix 毫秒时间。查询不会连接端口、清理锁、启动或关闭浏览器，也不会把外部进程接入会话。实际启动或复制前仍会重新检查。

自动选择空闲 CDP 端口，创建明确的新标签，安装监听后才打开 `--url`，因此能记录目标页面首次加载时的请求。省略 URL 时打开空白页，随后自行访问网站。只需构建 `aad-cli`，不依赖旁边另装 `aad-browser`；浏览器发现与登录资料复制复用已有启动器的共享实现。

停止时关闭本次启动的浏览器。默认新 profile 与临时登录副本随后清理；显式指定的 `--profile-dir` 保留。附加模式不关闭用户已有浏览器。当前不提供录制结束后保持新启动窗口的参数。

`--profile-dir` 是完整的工作 **user-data-dir**（包含 `Local State`、`Default` 等），不是其中的 `Default` 子目录，也不应直接指向日常默认数据目录。源目录或工作目录被占用时，默认保留已有窗口。要继续工作，可以根据任务选一条路。

- 只看现有窗口时，先用 `aad apps` 找到 `resource_id`，再用 `aad describe <resource_id>` 读取桌面无障碍接口提供的内容。MCP 用 `control_targets` 和 `control_observe`。这条路不能录制网页网络请求。
- 现有浏览器已经开启 CDP 且知道端口时，用下文的附加模式。可以从空白环境重新开始时，MCP 用 `browser_open({"browser":"chrome","headless":true})`。它启动独立实例，不带原窗口的登录状态。只换资料目录但仍打开可见窗口，可能抢走焦点。
- **同一 user-data-dir 中多个 profile 可能共用浏览器进程，关闭时会丢失未保存的输入。** 先征得使用者同意，再用 `--kill-browser` 或 MCP 的 `close_running: true`。启动器按当前用户、浏览器可执行文件、资料目录及进程身份确认归属后结束该浏览器进程树。无法核实归属时拒绝关闭，不按进程名称批量结束。

设置 `AAD_EXECUTION=background` 后，录制器在读取资料前拒绝 `--kill-browser`。共享桌面上只允许启动带 `--headless` 的无界面浏览器，或[连接现有 CDP 端口](background-execution.md#怎么用)。

Linux 上没有任何进程持有资料目录、只剩上次留下的 `SingletonLock` 时，按 Chromium 自己的规则判断它是不是残留，是就删掉 `SingletonLock`、`SingletonSocket`、`SingletonCookie` 再启动，不需要 `--kill-browser`（不结束任何进程）。判为残留要同时满足：aad 在初始 PID 命名空间里（看得到所有进程）；锁里的主机名是本机；锁里的 PID 已经不存在、是内核线程，或是可执行文件不属于 Chrome / Edge / Brave 的进程（沙箱里的浏览器随沙箱结束后，锁里记的是沙箱内部的 PID，在宿主上可能正好是别的进程）；`SingletonSocket` 不存在、指向已经不存在的文件，或者文件还在但连不上（浏览器被强杀后 socket 文件会留在 `/tmp`）。socket 有进程在听、PID 是正在运行的浏览器、读不到 PID 的信息、锁属于别的主机时照旧拒绝，错误信息的括号里写明是哪一条。Windows 的 `lockfile` 只在浏览器仍持有时拒绝，残留文件本来就不挡启动。

Linux 上，`TMPDIR` 过长可能使 Chromium 无法创建 `SingletonSocket`。AAD 按 Chromium 的常见路径长度检查，必要时在 `/tmp` 下建立指向原目录的私有短链接。只有受管浏览器子进程（包括 `--browser-executable` 指定的程序）看到的 `TMPDIR` 会变短。临时文件、工作资料和下载文件仍留在原位置。

不同发行版的套接字前缀可能更长，`aad-browser --detached` 和 `aad watch --browser` 也不会建立短链接。若遇到路径长度限制，请在启动前将 `TMPDIR` 设为较短、私有且可写的目录。

正在使用的 CDP profile 也可以直接用下面的附加模式。强制结束 AAD 父进程可能留下浏览器进程、临时目录、短链接或 `.aad-recording.lock`。确认对应进程已退出后再清理，正常 Ctrl+C/stop 会自动收尾。

已有 profile 通过登录资料副本参与录制：复制公共 `Local State` 和**选中的** profile 的 Cookies、Preferences、Login Data、Web Data 等，不混入其他 profile 的登录文件，也不包含 localStorage/IndexedDB。副本统一放入工作目录的 `Default`，后续直接用 `--profile-dir` 即可复用。结合 `--profile-dir <new-working-dir>` 可保留副本，目标目录必须尚不存在、父目录已存在。现代浏览器加密、站点存储和企业策略可能令登录不能迁移；不能保证复制 Cookie 就必然登录。需要完整保留站点状态时，使用同一个工作 profile 登录一次、后续直接复用。

AAD 的资料占用使用操作系统文件锁（`.aad-recording.guard`）：正常关闭会话时释放，浏览器进程单独退出时也会释放（MCP 服务可继续运行），持有租约的 AAD 进程崩溃或被强制结束时由系统自动释放；遗留的 `.aad-recording.lock` 不再单凭文件存在就阻止重开。guard 文件会保留，不要删除它。旧版的空锁没有持有者信息，只有确认没有其他可能持有它的 AAD 进程时才自动回收；仍有其他 AAD 会话时先正常关闭它们再试。MCP 调用方关闭浏览器应先等待 `browser_close` 返回，再断开标准输入，给浏览器退出和资料清理留出时间。

旧参数迁移：`--browser edge-login` 或 `--copy-login` 改为 `--browser edge --existing-profile [ID]`；`--copy-profile-from DIR` 改为 `--existing-profile [ID] --profile-source DIR`。`aad-browser` 与 `aad watch --browser` 同样使用独立的 profile 参数和显式 `--kill-browser`。`watch` 的 detached 登录副本必须指定新 `--profile-dir` 以明确保留位置；占用的 CDP 端口不会被 profile 参数覆盖，应换端口或使用 `browser-record` 自动分配。

用当前仓库构建 CLI；文中的 `aad` 指该构建产物或已安装的同版本可执行文件：

```powershell
osdk exec --tool rust -- cargo build --locked -p aad-cli
```

已有浏览器开启 CDP 时，仍可直接附加。`--page` 与 `--browser` 互斥：

```powershell
# 先列出标签。复制目标页面的 id；不按标题猜测，也不会取第一个标签。
aad browser pages --cdp-port 9222

# login-recording 必须是一个尚不存在的目录。
aad browser record start --cdp-port 9222 --page '<page-id>' --out ./login-recording
```

多个窗口里有同名标签时，用 `aad browser pages --cdp-port 9222 --windows` 查看每页所属的窗口。普通 `pages` 和 `browser record targets` 仍只列 `id`、`title`、`url`。

- `cdp_window_id` 由当前浏览器分配，同一窗口的标签共用这个编号。录制时仍传页面的 `id`，这个编号也不能用作系统窗口句柄。
- `window_state` 可能为 `normal`、`minimized`、`maximized` 或 `fullscreen`。窗口状态和列表顺序都无法说明哪个标签被选中、哪个窗口有焦点或哪个页面有弹窗。

查询只向浏览器读取窗口信息，不连接页面、运行网页脚本或切换标签。页面列表和所有窗口查询共用 3 秒，单页窗口查询最多等 250 毫秒。列表读取成功后，即使窗口信息不受支持、页面关闭或查询超时，也按原顺序保留各页，无法确认的字段填 `null`。

`aad browser record targets`（也可用 `aad browser pages`）或开始录制时连不上 CDP，CLI 仍退出 1，返回 `BROWSER.RECORDING_FAILED`。MCP 的 `browser_record_start` 返回 `BROWSER.FAILED`。两者的 `details.failed_stage` 为 `cdp_attach`，`details.browser_port` 是使用的端口，`cause.message` 保留底层原因，最多 512 字节。

`details.reason` 区分端点不可达（`endpoint_unreachable`）、超时（`timeout`）和协议错误（`protocol_error`）。先核对目标浏览器的调试端口。连接失败不能判定哪个浏览器开启了调试，录制器不会扫描其他端口或重启浏览器。若端口能访问但原页面已关闭，重新列出标签，选择新的页面 ID。

开始后正常操作网站。可以在另一个终端标记关键结果或停止：

```powershell
aad browser record mark --out ./login-recording --note '点击这里出现二维码；扫码后个人菜单可见'
aad browser record stop --out ./login-recording
```

原终端按 Ctrl+C 同样会正常收尾、移除监听并生成步骤说明。`stop`/`mark` 返回的是请求已写入；以录制进程退出及 `manifest.json` 的最终状态为准。也可以使用 `--seconds 120` 定时结束。

### 把两次操作之间的业务前提记成等待

普通 `--note` 只是说明，不会进入回放。需要回放先等到某个元素出现再继续时，给 `mark` 加 `--wait-name`：

```powershell
# 先看到「校验完成」再打标，等 mark 返回成功后才做下一步操作。
aad browser record mark --out ./login-recording `
  --wait-name '校验完成' --wait-role status --within-ms 8000 `
  --note '等到校验完成才继续'
```

- `--wait-name` 精确匹配元素名称，必填；非空白、不超过 1024 字节、不含 `${{`。
- `--wait-role` 可选，用来在名称重复时缩小范围；非空白、不含 `${{`。
- `--within-ms` 可选，回放预算，1–30000 毫秒，默认 5000。
- 只在显式带 `--wait-name` 时形成可执行等待；`--wait-role`、`--within-ms` 只能跟着它用。
- 打标时在录制页的主文档上重新观察，只有唯一命中且回放能按地址选回这一页时才保存为已绑定检查点；首版不搜索 iframe 和弹出页。
- 绑定失败（名称打错、命中多个、观察被截断、页面不可用）时 `mark` 报 `RECORDING.CHECKPOINT_UNBOUND`，并把这个失败的声明按顺序记入录制。失败声明会挡住转换；在下一个页面操作之前重新打标成功即可取代它，否则要重录。
- 录制器不支持检查点（旧版录制器、混合录制）时 `mark` 报 `RECORDING.CHECKPOINT_UNSUPPORTED`，不连接浏览器也不写命令。
- 命令写入后录制器 10 秒内没有记下这一行时报 `RECORDING.CHECKPOINT_UNCONFIRMED`，先结束录制再用 `browser record steps` 核对。

## 参数与行为

| 参数 | 默认 | 含义 |
| --- | --- | --- |
| `--browser` | 不启动 | `edge/chrome/brave` 自动启动；与 `--page` 二选一 |
| `--url` | 空白页 | 自动启动时在监听就绪后打开的网址 |
| `--profile-dir` | 新临时目录 | 创建/复用并保留工作 profile；复制模式要求新目录 |
| `--existing-profile [ID]` | 不使用日常 profile | 使用已有 profile 的登录副本；省略 ID 时必须只有一个候选 |
| `--profile-source` | 日常资料目录 | 已有 profile 的来源 user-data-dir；start 需配合 `--existing-profile` |
| `--kill-browser` | 关闭 | 明确允许结束占用源/工作目录的浏览器并启动；不影响其他资料目录的浏览器 |
| `--browser-executable` | 自动发现 | 指定浏览器可执行文件，配合 `--browser` |
| `--headless` | 关闭 | 无可见窗口启动，主要用于测试 |
| `--cdp-port` | `9222` | 仅附加模式；启动模式自动分配端口 |
| `--page` | 无 | 附加模式的精确 page ID |
| `--out` | 必填 | 新目录，不覆盖旧记录 |
| `--seconds` | `0` | 0 表示持续到 Ctrl+C 或 stop |
| `--redact-network` | **关闭** | 开启后按字段名过滤 Cookie/Authorization、密码、token/ticket 等；JSON 保留业务字段，无法解析的正文省略为占位符 |
| `--body-limit` | `32768` | 每条文本请求/响应正文上限，单位字节；0 跳过正文，最大 1MiB |
| `--max-bytes` | `104857600` | 100MiB 会话证据预算；到达后明确标记 incomplete，不静默继续 |
| `--no-screenshots` | 关闭 | 不生成截图 |
| `--no-follow-popups` | 关闭 | 只记录选中页及其 frame，不跟随 opener 关联页面 |

例如需要网络脱敏时：

```powershell
aad browser record start --page '<page-id>' --out ./login-filtered --redact-network
```

脱敏是按常见字段名进行的可选过滤，不是任意站点的通用秘密识别器；它只影响网络证据。截图、页面文字、用户备注采用各自的记录行为，截图当前没有自动遮蔽。密码输入框值不通过页面事件读取，此规则不改变网络默认保留原值的行为。

响应正文以浏览器 CDP 实际提供的内容为准：文本/JSON 等可读取类型才取 body；二进制图片不作为响应 body 导出。超限截断、浏览器缓存淘汰导致正文不可取、重定向、尚未完成等状态显式记录。不会声称得到完整的线上字节流。

## 输出与降噪

```text
login-recording/
  manifest.json                # 配置、范围、complete/incomplete、覆盖盲区、丢失统计
  walkthrough.md               # 先给 AI 阅读的简短步骤说明
  steps.jsonl                  # 每步完整动作、目标候选、关键变化、截图及请求引用
  evidence/
    actions.jsonl              # 动作检查点；连续输入用 edit_update 更新同一步
    ui.jsonl                   # 界面变化详情；按 step_id 查询
    network.jsonl              # 请求/响应及轮询分组；按 id 查询
    network-requests.jsonl     # 每个请求的 start/finished 阶段与自身时钟、栈身份
    request-index.jsonl        # 每个请求到最终组头的索引；附录制时的组头
    network-extra.jsonl        # CDP ExtraInfo 里的真实请求/响应头
    network-streams.jsonl      # WebSocket/SSE 消息（有采集到时生成）
    health.jsonl               # 事件溢出、附加空窗、截图缺失等（发生时生成）
  images/<sha256>.png          # 关键检查点截图，按内容去重
  commands.jsonl               # mark/stop 控制请求（使用时生成）
```

- **操作顺序**：保留每次点击；只合并同一文档、同一元素的连续输入，跨点击/提交不会归并。记录输入目标 locator 候选与来源 `trusted` 标记。
- **界面**：读取可见区域的命名控件、弹窗、文本、图片/Canvas 等语义信息，比较 value/enabled/checked/expanded 等状态。class/style 变化本身不会逐条进入日志。每个快照最多 100 个关键元素，截断有标记；每步摘要最多 12 项，更多变化保存在 UI 证据文件。
- **网络**：Document/XHR/Fetch 等保留详情；普通静态资源主要计数，URL 含 qr 的资源及错误请求保留详情。相同请求、响应体、业务状态的连续轮询归并次数；waiting→confirmed→waiting 保留三段变化。补充头按原始 wire_key 及接收时间另存，避免将不同重定向 hop 的 ExtraInfo 错配。
- **截图**：基线、操作后的界面变化、导航和 mark 请求触发；每步最多 3 张，节流及内容去重。截图前后校验主文档 loader，跨导航的图不冒充同一状态。操作太快时不保证每个中间画面都被拍到。
- **业务信息**：请求摘要会列出常见返回字段（如 status、qr_id、order_id、data.id），完整采集值仍在网络证据中。字段摘要不是脱敏。

对当前默认分组策略，时间戳每次都变化的 URL/body 不会强行合并，以免错误丢掉业务变化；站点专用的埋点/动态字段过滤尚未提供。默认分类也无法准确识别所有非命名二维码图片接口，可通过页面 src 和截图补充识别。

`walkthrough.md` 示例：

```text
点击「扫码登录」
目标：button「扫码登录」，id=login。
- 出现 dialog「使用手机扫码」
- 出现 canvas「code」
- 请求：POST /auth/qr/create → 200，1 次；证据 req-1。
  返回信息：status="created"，qr_id="fixture-qr"。
- 请求：GET /auth/qr/status → 200，3 次；证据 req-2。
  返回信息：status="waiting"。
- 请求：GET /auth/qr/status → 200，1 次；证据 req-5。
  返回信息：status="confirmed"。
- 出现 button「个人菜单」
```

给 AI 的输入以该说明为主；需要判断参数或提取字段时，再按 req-id/step-id 阅读证据。等待条件是从观察结果推导的候选，不代表 HTTP 200 就是业务成功。生成的 skill 应保留手机扫码等人工步骤、参数及成功检查，执行时重新观察并校验目标；录制内的 node_id 不是可长期复用的操作句柄。

需要重新生成说明时：

```powershell
aad browser record export --out ./login-recording
```

## 回放

录到的操作可以转成和 `aad record` 一样的平台无关步骤（`control-steps/1`），用 `aad run` 重放：

```powershell
aad browser record steps --out ./login-recording                    # 只看转出的步骤和跳过的操作
aad browser record steps --out ./login-recording --save 后台开权限  # 另存为录制和工作流
aad run 后台开权限 --permission desktop.input --permission desktop.observe
```

每一步按页面地址（到路径为止，去掉查询和锚点）找页面，按控制会话自己的角色和名字找元素：录制脚本和控制会话用同一份命名规则（`aad-browser/src/naming.js`），所以录下的名字回放时能找到同一个元素。页面和它里面的同站 iframe 地址前缀相同时，选地址完全一致的那个。连续输入合并成一次填写，点进输入框或勾选框的那一下并入它引起的修改，勾选框和单选框记成勾选，Enter 记成按键，表单提交不单独成步（引起它的点击或 Enter 已经是一步）；密码框的内容不保存，改成运行时输入。回放前浏览器要已经打开那个页面（例如 MCP 的 `browser_open`）。这个版本以前的录制没有控制会话的定位，转换时列在 `skipped` 里。

带 `--wait-name` 打下的已绑定检查点会按录制顺序变成一次只读等待：在两次动作之间读该元素的 `present`，期望为 `true`，预算用 `--within-ms`。等待只在两次操作之间生成一次，不会把两侧的相邻动作归并到一起。预算内元素没出现时该步骤以 `STEP.CHECK_FAILED` 失败，后续操作不执行。检查点损坏或仍生效的绑定失败会让整次转换失败并给出源行，`--save` 也不会覆盖已有录制或工作流；已被后续成功标记取代的失败声明列在 `skipped` 里。

### 请求归属与“等待某个请求完成”的候选

录制器按动作意图的时间窗和脚本 initiator（含异步父链）判断请求属于哪一步，结果写入 `evidence/attribution.jsonl`，请求详情写入 `evidence/network.jsonl`。只有证据支持时才标 `assigned`，本版最高为 `medium`；时间窗外的后台请求、跨 frame 但缺少可核查消息来源的请求、以及与多个动作无法区分的请求，分别标 `unassigned` / `ambiguous`，不会硬塞给最近一步。`walkthrough.md` 在每步下列出方法、完整地址、状态、生命周期和是否轮询；未归属和歧义请求单列，并保留 `req-*` 证据引用。旧录制没有这些证据，按 `legacy` 说明，原动作和显式检查点照旧。

跨 frame 时以发起脚本所在的 frame 为准：录制器从 initiator 栈顶 `scriptId` 查到执行上下文，再映射到所属 frame；若该 frame 与某个动作所在 frame 一致、时间窗内只有这一个匹配动作，则标 `assigned` / `medium`，理由包含 `cross_frame`、`stack_context`、`within_window`。请求自身的 `frame_id` 仍是实际发出它的文档，不会被改写；iframe 点击经主文档发请求时，两者分别记录。栈缺失或映射不到 frame 时不跨 frame 归属，保留 `unassigned`。

后台定时请求按动作前的周期样本识别：同一执行上下文里同一栈指纹在最早一次动作意图之前已出现、且至少出现两次的请求，视为动作前就在运行的背景模板，标 `unassigned` / `background_or_timer`。判定用的是动作前样本，不靠 URL 关键词，也不因请求恰好落在时间窗内就归给点击。

每条请求、意图和消息在到达时保存换算后的时间区间。之后页面导航、上下文清除或会话断开会让实时时钟映射失效，但旧证据仍用它自己的区间参与判定，不会被新时钟重算成 `clock_missing`。

`evidence/request-index.jsonl` 每个请求一行，记录它属于哪个展示分组。停止时录制器按开始时间重新分组，`group_ref` 指向最终 `evidence/network.jsonl` 里的组头；`recorded_group_ref` 保留录制完成时第一次刷盘或折叠到的组头。同一端点的请求完成顺序与开始顺序相反时，两者会不同：最终组头可能是后完成、先开始的请求。用 `group_ref` 找最终分组，用 `recorded_group_ref` 回看录制期间的折叠关系。收尾时原来没有索引行、为缺失请求补建的行没有 `recorded_group_ref`，`group_ref` 指向最终组头；因缺少折叠模板而未重建的请求保留原索引行，`group_ref` 可能仍指向不存在的组头，离线校验会把这种缺口报出来。

`aad browser record steps` 会把归属为 `assigned`、置信度 `medium`、生命周期 `finished` 的 XHR/Fetch 请求，作为 `request_wait_candidates` 附在最终回放步骤上，每步最多 8 项。候选只是建议，写明匹配的方法和完整 URL、完成条件 `loadingFinished`、失败即失败、默认 5 秒超时，以及 `business_completion:false`。轮询类请求也会生成候选，但带 `polling_requires_page_checkpoint`，表示传输结束不等于业务就绪。`--save` 会把候选保留在 Recording 的步骤里，并写入 Workflow 的 `metadata.annotations.request_wait_candidates`。当前 `aad run` 不会自动等待：人/AI 按 `request_refs` 核对证据后显式改写工作流才会生效。HTTP 200 不代表业务完成，业务就绪仍用 `mark --wait-name`、`read` 和 `expect`。

### 画布上的对象移动后，仍点击同一个对象

录制器只为主文档画布上的可信、无修饰键左键点击导出 `click_object`。有 `data-aad-scene` 的编辑器画布按点击时发布的对象框核对命中，保存唯一的稳定 `id`。即使两个对象同名、后来互换位置或改名，只要编辑器保持该 ID，回放仍能定位它。

没有发布对象的流程图则只识别**点击瞬间可见的区域**。例如两个框都叫 `REVIEW`，只有一个紧跟 `PAY`，导出的动作是：

```json
{"type":"click_object","query":{"label":"REVIEW","after":"PAY"},"options":{"source":"flowchart"}}
```

录制器在该帧上用回放的匹配规则验证标签、形状和已确认的直接前后关系；不保存点击坐标、临时像素 ID，也不在页面重绘后补猜。点击背景、遮挡或透明画布、对象重叠、无效编辑器数据、同名且关系仍相同等不能确认唯一命中的情况，都会在导出的 `skipped` 中标为 `canvas_object_unresolved`，不会退回到点画布中心。

**从画布顶部开始回放，无需预滚动。** 录制像素点击时，如果只看得到画布的一部分，步骤和 Recipe 的 `query` 会多一个字段，例如 `"view_hint":{"fx":0.45,"fy":0.72}`。它是当时**可见区域的中心**相对于全画布宽高的比例，不是鼠标位置、对象中心或额外的匹配条件。完整画布和编辑器对象不带此字段。

回放先按语义查当前视野；如果已经唯一命中，就在对象的当前位置点击。仅当当前视野确定没有匹配且画布只部分可见时，才用提示恢复录制区域，再识别一次。找不到、匹配不唯一或可见性无法核验，都不会按提示位置点击。提示不搜索整张画布：目标若移到两个视野之外，仍需先滚动到可辨认它的位置。旧录制没有提示，仍只查询当前视野。

`--no-screenshots` 关闭检查点截图，不关闭这种对象识别。像素识别在点击处理程序内冻结已核验的可见画面，不调用带 `clip` 的 CDP 截图；临时图像最多 200 万像素、每边不超过 2048，编码超过 768 KiB 即放弃。步骤和动作证据只保存选择条件或跳过原因，不保存这张图或页面发布的整张对象表。普通截图和网络证据仍遵循各自的录制配置。

### 回放时换一份附件

网页通过 HTML 文件输入框打开选择器时，可以手动选择文件。录制器将确认的选择导出为一个 `upload` 步骤。
回放时，附件输入必填。用 `aad workflows 报销附件` 查看保存的工作流，`inputs` 中对应项的
`schema` 是字符串数组。`cli_example` 给出带实际键名的 `--inputs`、上传目录授权和回放所需的两项桌面权限。
将占位值替换成一个或多个已授权目录内的绝对文件路径。假设输入键为 `rec1_files`，可这样换一份附件再运行。

```powershell
$dir = (Resolve-Path ./invoices).Path
$inputs = @{rec1_files = @((Join-Path $dir '新版发票.pdf'))} | ConvertTo-Json -Compress
aad run 报销附件 --permission desktop.observe --permission desktop.input --allow-upload-dir $dir --inputs $inputs
```

漏填附件或传入单个路径字符串时，`error.details.inputs_json` 给出同一格式的模板，`error.hint` 提示所需授权。
将附件键补进原输入对象后，提交完整对象重试。
通过 MCP 回放时，从 `describe_workflow` 的 `inputs_template` 构造 `run_workflow` 的 `inputs`。
上传目录由服务方在启动时用 `aad mcp --allow-input --allow-upload-dir <DIR>` 授权，
可用 `control_capabilities` 查看 `upload_dirs`。

上传步骤只保存控件位置和参数名。页面自己显示的文件名、网络正文和截图仍按这次录制的证据设置采集。取消选择时会跳过该次上传。无法确认哪个文件框完成了选择时，会给出原因供审阅。

### 网站改版后，修复一个步骤

在桌面编辑器点「打开… → 选择浏览器录制目录」，选择含 `steps.jsonl` 和 `images` 的目录。通过左下角的调试端口连接浏览器，选择当前页面。打开步骤的编辑按钮，再点「对照并替换元素」。失败的步骤会直接显示该入口。

左侧显示录制时该步的截图，右侧可以从当前窗口选元素，点「检查所选元素」查看匹配结果和可用截图。确认后点「替换步骤目标」，再保存录制。试跑时先将页面放在这一步的起始状态，点「从这一步试跑」查看即将执行的范围。前面的步骤会跳过，后面每步会实际执行。

### 在已经打开的文件选择器里选文件

Chromium 已经弹出系统文件窗口时，先用 `aad browser pages` 找到发起操作的页面 ID，根据网页请求选择文件、目录或保存位置。

```powershell
aad browser pages --cdp-port 9222
$page = '<页面 ID>'
$dir = (Resolve-Path ./invoices).Path
$source = Join-Path $dir '发票.pdf'

# 网页附件框。多选时重复传 --file。
aad browser choose-files --cdp-port 9222 --page $page --allow-input --allow-upload-dir $dir --file $source

# 网页通过 showOpenFilePicker() 向系统请求一个文件句柄。
aad browser choose-files --cdp-port 9222 --page $page --allow-input --allow-upload-dir $dir --file $source --native-file

# 网页通过 showDirectoryPicker() 请求一个已有目录。
aad browser choose-directory --cdp-port 9222 --page $page --allow-input --allow-directory $dir --directory (Join-Path $dir '十一月')

# Linux 上网页附件框已经弹出“上传文件夹”。快照放在源目录外，使用新路径。
$stage = Join-Path (Resolve-Path ./private).Path 'invoice-snapshot-001'
aad browser choose-directory --cdp-port 9222 --page $page --allow-input --allow-upload-tree $dir --upload-tree-stage $stage

# 为“另存为”选择一个尚未使用的文件名。目录须已存在。
aad browser save-as --cdp-port 9222 --page $page --allow-input --allow-save-dir $dir --file (Join-Path $dir '十一月账单.pdf')
```

附件选好后返回 `files_submitted`，原生文件句柄模式返回 `native_file_selected`。两者都会报告 `picker_closed`。若网页已经收到附件而对话框关闭失败，请先核对网页上的附件。旧命令 `aad do choose-files` 仍可使用。脚本从“添加附件”按钮开始时，`page.chooseFiles` 可以在一次脚本调用内完成点击和选择。[浏览器脚本示例](browser-script.md)

选择目录后返回 `directory_selected`、`picker_closed` 和实际选择的路径。`--allow-directory` 指定允许公开给网页的目录范围，`--directory` 指定本次选择的已有目录。Linux 已在 X11 的 GTK portal 和 KWin Wayland 的 GTK、KDE portal 核对了系统返回给 Chromium 的目录 URI。浏览器随后可能另行询问是否允许该网站访问。Windows 需要前台标准目录窗口，macOS 需要能识别目录提示和完整路径的可见列表行。两个平台的交互桌面均 **[待验证]**。[目录回读用例](../tests/browser/portal-directory.mjs)

网页的“上传文件夹”使用 HTML `webkitdirectory` 附件框。命令把指定目录复制到私有快照，在已经打开的系统窗口中选择快照。返回的 `snapshot` 是浏览器拿到的路径。`file_list: verified` 表示网页收到的相对路径和文件大小与快照吻合。`pending` 表示网页仍未更新文件列表，Chromium 可能正在等操作员确认上传。`unavailable` 表示页面已无法回读。保留快照直到上传结束。[快照条件与大小限制](browser-script.md#选择整个目录chromiumlinux)

另存为成功后返回 `destination_selected` 和路径。文件由网页或浏览器随后写入。流程需要验收最终文件时，继续检查内容或摘要。已有文件和悬空符号链接都会被拒绝。网站通过后台任务生成下载时，还可以[按任务号取得并核对文件](browser-download-export.md)。

| 平台 | 窗口与使用条件 |
|---|---|
| Linux Wayland | 已在 KWin 上分别用 GTK 和 KDE 文件窗口跑通附件、原生文件句柄和另存为。请给任务单独开一个浏览器实例，只留一个标签页。桌面 portal 通过 D-Bus 标识请求和浏览器进程，调用时省略 `--window`。 |
| Linux X11 | 附件覆盖 GTK 3、GTK 4 和 GTK portal。GTK portal 已验证原生文件句柄，以及网页实际写出新文件。可通过 `--window` 额外指定 XID。 |
| Windows | 接管 Chromium 所属的前台标准“打开／另存为”窗口，可通过 `--window` 指定 HWND。使用本地盘的普通文件，另存为时带完整扩展名。**[待验证]** 需要交互式 Windows 桌面。[Windows 浏览器用例](../tests/windows/native-browser-picker.test.mjs) |
| macOS | 接管挂在浏览器窗口上的 AppKit 文件面板。原生打开模式需要在列表中看到带完整路径的文件行。保存支持当前目录，或面板能识别并直接打开的可见目录，保留建议扩展名。**[待验证]** 需要已授予辅助功能权限的 Mac。[AppKit 用例](../crates/aad-macos/tests/browser_picker.rs) |

原生文件句柄和另存为都需要能唯一确定发起者。请将页面放在单标签窗口内，使用没有子 frame 的页面。Windows、macOS 和 X11 通过浏览器窗口区分发起者，其他独立窗口可以打开带跨站 iframe 的页面。Wayland 的 portal 通过浏览器进程区分发起者，需要使用单页面浏览器实例。HTML 附件模式通过网页上已弹出选择器的文件控件确定目标。来自 `file://` 的网页还需要用 `--allow-browser-file-dir` 单独授权页面所在目录。[Linux 浏览器用例](../tests/browser/native-portal-picker.test.mjs)

KDE 文件窗口须在前台，焦点在“名称”框内。原生打开和另存为支持路径分量中的中英文字母、数字、点、下划线、短横线和内嵌空格。另存为时若窗口勾选了自动扩展名，请先取消勾选，再传入带目标扩展名的文件名。可用 `tests/linux/verify-browser-file-portal.ps1 -Desktop wayland -Backend kde` 在独立的 KWin 会话复现三个流程。[KDE 浏览器用例](../tests/browser/native-kde-picker.test.mjs)

### 录下网页的“另存为”

录制 Chromium 页面时，点击导出按钮或用 Enter 触发网页的 `showSaveFilePicker()`，在系统窗口选好新文件。停止录制后，`browser-record steps` 会把触发按钮和成功的选择合成一个 `save_as` 步骤。取消窗口会跳过这次触发。导出的步骤用参数表示目的地，回放可以换目录和文件名。

网页使用 `<a download>` 链接，且浏览器开启“下载前询问保存位置”时，也能录出 `save_as`。录制器会核对触发链接、下载事件和实际弹出的保存窗口。回放会等待下载完成，并对照下载字节数检查新文件。取消保存会跳过这次下载；直接下载到默认目录时，记录保留原来的链接点击。此流程已在 Linux X11 的 Chromium 原生 GTK 4 窗口录制和回放。[下载链接用例](../tests/browser/record-download-save-as.test.mjs)

```powershell
aad browser-record steps --out ./ledger-recording --save export-ledger
# 从上一步返回的步骤读取 input.name，例如 rec1_destination。
$inputs = @{rec1_destination = (Join-Path $dir '第二次导出.csv')} | ConvertTo-Json -Compress
aad run export-ledger --permission desktop.input --permission desktop.observe --allow-save-dir $dir --inputs $inputs
```

回放会先检查授权目录和目标文件名，再操作录下的按钮。给工作流一个尚未存在的文件名。Linux 上已通过网页文件句柄和磁盘两处读回回放写出的内容。[录制与回放用例](../tests/browser/record-save-as.test.mjs)

## 完整性与当前边界

- CDP 断连、写入失败、超预算会失败退出并尽力写入 `incomplete`，不要把缺失当作用户没有操作。网络和步骤分组在正常停止时最终落盘；崩溃时可读动作/UI 检查点，但不能保证所有内存中的请求分组已保存。当前不自动重连恢复录制。
- 已收尾的录制在离线入口核对 `manifest.json` 的 `steps` 与 `steps.jsonl` 的非空行数，并要求 ID 从 0 起连续、按序。不一致时 `summary` 照常报告清单计数，但设 `needs_review=true` 并附 `integrity`（`RECORDING.STEPS_INCONSISTENT`、预期/实际行数、精确的 `missing_count`、按升序最多 64 个 `missing_ids` 及 `missing_ids_truncated`）；缺失集合由实际记录的有效 ID 扫描缺口得出，成本随文件大小而非 `steps` 增长，`steps` 为 `u64::MAX` 时也能立即完成。`export`、`steps` 和 `steps --save` 在写说明、输出草案或保存工作流前失败退出，提示取回完整副本。完整目录的输出不变。
- 同进程 iframe 与跨进程 iframe 有独立上下文归属。跨进程 frame 附加前的短暂空窗会写 health；登录 popup 每秒按 opener 关系发现，初始请求可能早于附加，记录明确的 gap。无 opener 关系的新标签、其他已有标签不在范围内。
- 不独立附加 service worker；不是“全浏览器所有网络”。Canvas 内部独立重绘靠检查点截图，不具备持续像素变化检测。
- UI 证据按采样时状态记录，多个快速操作之间的短暂界面可能未被拍到。网络与动作的对应是时间/frame 关联推断，不是因果证明。
- 采集本身只读，不安装 fetch 拦截，不禁用缓存、不重发请求，不增加接受裸坐标或任意 JS 的 MCP 工具。显式 `--browser` 的启动阶段会创建新标签，并在安装监听后导航到 `--url`。

## 验证

2026-10-24 在 Linux 的真实 Edge headless 进程、独立 profile 和 loopback fixture 上验证；输入是测试夹具的合成事件，不等同于真人物理输入：

- 输入→输入→点击、重复点击、不同无标签输入框、队列溢出计数。
- 二维码弹窗/Canvas、按钮状态变化、关键截图（已人工回读截图），最终个人菜单。
- 网络默认保留 query/header/Cookie/postData/response 中的测试原值；显式开启脱敏后对应测试敏感值消失。
- 四次状态轮询形成两组（3 waiting + 1 confirmed），服务端独立请求计数核对通过。
- 同源 iframe、跨域 OOPIF、整页导航前点击、关联 popup 的操作与关闭、无关标签隔离。
- mark、stop、Ctrl+C、停止后移除监听、旧产物拒绝覆盖、断连标记 incomplete。
- CLI 自动启动、首次 Document/XHR 请求捕获、自动分配端口和明确页面选择、临时 profile 清理、工作 profile 重启后的 Cookie/localStorage 保留、从已关闭的测试 profile 复制 Cookie、拒绝同 profile 并发使用且不关闭原浏览器。
- 唯一 profile 自动选择、多 profile 列表与歧义拒绝、重复显示名称按目录 ID 区分、选择非 Default profile 的文件复制；无 CDP 的占用浏览器默认保留，显式 `--kill-browser` 后重启，错误 profile/复制目标不触发关闭，另一个资料目录的浏览器仍可正常读取。

资料锁回归（`launch::lease::tests`）：确认活跃租约不能抢占、正常释放后立即重开、持有租约的子进程被强制结束后自动恢复、浏览器单独退出而宿主仍存活时自动释放、旧版空锁仅在无可能的持有者时回收。Linux 子进程验证和 `aad-browser` 测试、Clippy 通过；Windows 的对应进程退出回归待验证。

一次该测试夹具的默认原值录制：7 步、4 张去重截图，`walkthrough.md` 为 3138 字节，全部产物约 80KiB。这是本地 fixture 的实测体积，不是实际网站的压缩率或容量保证。

复现命令（按本机路径设置浏览器；GUI/浏览器实测串行）：

```powershell
osdk exec --tool rust -- cargo build --locked -p aad-cli -p aad-browser
osdk exec --tool rust -- cargo test --locked -p aad-browser -p aad-cli
osdk exec --tool rust -- cargo clippy --locked -p aad-browser -p aad-cli --all-targets -- -D warnings
# 任一 Chromium 系浏览器均可：测试按可执行文件名推断 --browser（msedge→edge、brave→brave，其余→chrome）。
$env:AAD_TEST_CHROME = '/usr/bin/google-chrome'
# 默认使用 target/debug/aad；AAD_TEST_CLI 可改指其他构建。Linux CI 每次提交都会运行。
node --test --test-concurrency=1 tests/browser/launch.test.mjs tests/browser/observer.test.mjs tests/browser/recording.test.mjs
# 对象录制：独立临时 profile，可信输入；检查重绘、重名关系、Recipe 回放、遮挡和跨 DPR 滚动。
node --test --test-concurrency=1 tests/browser/record-canvas-objects.test.mjs
# 显式等待检查点的真实录制与回放：0/2/4 秒就绪与超时；独立 Xvfb、临时 profile、回环 CDP。
$env:AAD_TEST_CHROME = '/usr/bin/chromium'
$env:OMEM_ARTIFACTS = '<dir>'
xvfb-run -a --server-args='-screen 0 1280x800x24 -nolisten tcp' node tests/browser/record-checkpoint-trial.mjs --aad target/debug/aad
# 动作→请求归属：冲突/过期页时钟需要默认关闭的测试钩子。先用 feature 构建，
# 再设 AAD_TEST_CLOCK_HOOKS=1 运行；普通构建会跳过这两例，其余用例照常。
osdk exec --tool rust -- cargo build --locked -p aad-cli --features aad-browser/lifecycle-test-hooks
$env:AAD_TEST_CLI = '<repo>/target/debug/aad'
$env:AAD_TEST_CLOCK_HOOKS = '1'
xvfb-run -a --server-args='-screen 0 1280x800x24 -nolisten tcp' node --test --test-concurrency=1 tests/browser/record-attribution.test.mjs
```

Windows 11 + Chrome 本机串行 7/7 通过（2026-11-07）。Windows 上 Node 无法向子进程发送 Ctrl+C，生命周期用例改用 `browser-record stop` 优雅停止。本机 Edge 以相同参数启动后在 CDP 就绪前即以退出码 0 退出（无相关组策略），原因未查，Edge 下的这组用例 **[待验证]**。

`[待验证]` Windows/macOS 的目标浏览器、真人中文 IME/物理点击、真实站点 SSO/扫码、企业策略，以及至少 30 分钟的性能与容量基准。当前结果不代表这些环境均已通过。


MCP 的录制归属于当前控制会话。control_close 或断连会取消并等待
所有录制线程退出，包括通过端口附加的外部页面、工具启动的浏览器，
以及正在初始化的录制。关闭后不再采集事件或写入截图；外部浏览器本身
保持运行。录制 CDP 回复等待会检查取消标记，不会为等截图回复而继续占用录制线程。
