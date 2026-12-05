# 网站导出账单：按任务下载并验收

`aad browser download-export` 处理**已经创建**的导出任务。调用方提供任务列表 URL、从网站得到的任务号、下载按钮和预期文件名。AAD 等待页面上这一项就绪，只点一次，再验收当前 Chromium 会话实际保存的文件。不需要知道网站的创建任务、轮询或签名下载接口。

例如，网站显示两行任务，下载链接都叫“下载”。目标行的无障碍名称是 `JOB-204`，该行显示日期“2026-11-19”和状态“生成完成”。将以下内容保存为 `bill-task.json`，把示例字段替换成该网站可观察到的精确名称：

```json
{
  "task_id": "JOB-204",
  "trigger": {"role": "link", "name": "下载"},
  "required_names": ["2026-11-19", "生成完成"],
  "expected": {"filename": "bill.csv"}
}
```

```powershell
aad browser download-export --url 'https://billing.example/exports' --spec ./bill-task.json --allow-input --headless --profile-dir ./billing-work --timeout-ms 900000
```

- 默认使用新启动的 Chrome，也可传 `--browser edge`、`--browser brave` 或 `--browser-executable`。省略 `--profile-dir` 会使用空的临时配置；需要登录时使用已经登录、未被占用的专用工作配置，不要指定日常浏览目录。CLI 只操作新启动的标签页，其主文档须到达传入的精确 URL（包括查询串和尾斜杠）。浏览器关闭后下载文件仍在本机。
- 默认搜索名称等于 `task_id` 的唯一 `row`。任务卡片可另传 `"scope":{"role":"group","name":"最近生成的账单"}`；若容器名称不是任务号，容器内必须有一个精确以任务号命名的元素。不是搜索任意一段包含任务号的文本。
- `required_names` 可省略，最多 16 个，例如期间、账户、完成状态。每项必须是该容器或其中一个唯一元素的精确无障碍名称。按钮或链接必须在同一容器内、名称唯一、可用。页面若需人工刷新或先点“查询”，CLI 不会猜测该操作；可用下述脚本按网站实际流程发起查询。
- `expected.filename` 填网站建议的**文件名**。可另传整数 `bytes` 和从独立清单或可信上游取得的 64 位十六进制 `sha256`。只给文件名（可附大小）时，触发器须有可唯一关联的下载地址。共享地址、已知同地址有重复请求、脚本按钮以及重定向后 URL 变化的链接，都须提供目标任务的独立摘要。回执里现场计算的摘要用于交接，账单行、日期或金额可用下文的 CSV 比对核验。

## 在现有流程里调用

在启动时允许输入的 MCP 会话中用 `browser_open` 打开 Chromium，然后在同一会话用 `browser_script`。脚本可先创建导出、读取回执，再把真实任务号与业务条件传入。例如当网站有一个名为“新建任务号”的只读输入框，且 `inputs` 提供上例的其他字段时：

```javascript
const id = page.read({role: "textbox", name: "新建任务号"}, "value");
return page.downloadExport({...inputs, task_id: id});
```

可以分两次调用：先创建任务并保存 ID，数分钟后只调用 `page.downloadExport(spec)` 下载，不必重新创建任务。一次等待默认 30 秒。CLI 上例等 15 分钟，最长 30 分钟（`--timeout-ms 1800000`）；通用脚本的 `timeout_ms` 仍以 120 秒为限。任务尚未就绪时，用同一份 spec 再运行只会复查同一任务，不会提交新任务。只通过端口连接的个人浏览器（含普通 `aad browser script --browser-port`）不会被改写下载目录，验收在点击前报 `BROWSER.EXPORT_UNTRACKED`。不支持 Firefox、弹窗新标签下载或系统“另存为”对话框。

## 如何判断结果

CLI 成功退出并返回 `result.verified: true`、`task_id`、实际匹配的 `scope`/`matched_names`，以及 `result.file` 的 `guid`、`frame_id`、`filename`、`path`、`bytes`、`sha256`、归属依据 `attribution` 和两项预期值校验标记。`attribution` 为 `link_url` 时表示下载 URL 精确匹配复核时唯一的链接地址，为 `expected_digest` 时表示已核对调用方提供的预期摘要。将 **`file.path`** 交给下一步。AAD 将实际读取、计算摘要的字节写入独立的 `verified-<UUID>/export.csv`（扩展名随文件而定）。关闭临时浏览器、删除临时配置或再次下载同名文件不会删除或覆盖这份副本。副本仍在临时存储中，应在系统清理前将需长期保存的文件归档，并由调用方清理下载目录。

点击前确认浏览器无进行中的下载并记下序号。之后只接收来自任务 frame 的唯一新 GUID。按 URL 验收时，AAD 检查目标文档的 Shadow DOM（包括封闭根），并在复核点击目标的同一轮比较文档内链接解析后的地址。下载事件的 URL 须与唯一的目标地址完全一致。发现共享地址或检查覆盖不完整时须提供独立摘要。调用方已知同地址可能有重复请求时也须提供独立摘要，请求链不在验收范围内。保存副本后再查一次下载归属，拒绝其他 frame、竞争下载、事件丢失、取消、名称或字节数不符。只读取 Chromium 完成事件明确报告的会话专用目录直接子文件，不扫描用户“下载”目录，不猜测缺失路径，不跟随文件软链接。单文件限 1 字节至 256 MiB。

CLI 失败时非零退出。独立 CLI 调用中，失败回执的 `completed_actions: 1` 表示已点击一次。归属不明时返回 `BROWSER.EXPORT_AMBIGUOUS`，其中 `error.effect` 为 `applied`，表示点击已派发。摘要不符时返回 `BROWSER.EXPORT_MISMATCH`。这两类失败均无验收文件路径。先核对原任务和浏览器下载记录，取得独立摘要后再决定是否重试。

## 核对 CSV 账单内容

CLI 可在**同一次下载**后做业务核对。把独立取得的、预期正确的完整收集 JSON 传给 `--compare-collection`；下载结果中的 `result.file.path` 是实际 CSV，不需要再点击或手工找文件。例如：

```powershell
aad browser download-export --url 'https://billing.example/exports' --spec ./bill-task.json --allow-input --headless --profile-dir ./billing-work --timeout-ms 900000 --compare-collection ./expected.json --decimal 金额 --decimal 税额
```

`expected.json` 可以是 `aad browser collect-table` 的完整结果，也可以按同一格式提供：

```json
{
  "complete": true,
  "columns": ["单号", "日期", "金额", "税额"],
  "row_key": "单号",
  "row_count": 1,
  "records": [{"单号":"A1", "日期":"2026-11-19", "金额":"7.00", "税额":"0.10"}]
}
```

CSV 表头须与 `columns` 一一对应，列和行的顺序可以不同。按唯一、非空的行键对齐；日期等普通列逐字符串比较，不猜日期格式或币种。`--decimal` 可重复指定非键列，按十进制比较并分别求和（如 `7` 等于 `7.00`）。两份输入各限 16 MiB、10,000 行。

查看 **`result.comparison.matches`** 判断业务是否相符；`result.verified` 只表示下载文件已核验。差异与 `totals` 中的 `expected` 来自收集 JSON，`actual` 来自下载文件。`missing` 是 CSV 缺少的预期行，`unexpected` 是 CSV 多出的行，`changed` 给出对应行和列的新旧值。报告包含两侧行数、全部差异数，最多展示 100 条明细。

内容不符以非零状态退出（`BROWSER.EXPORT_CONTENT_MISMATCH`），保留完整下载回执、文件和比较结果。预期集合不完整、CSV 表头错误、行键重复或金额不可解析等情况同样非零退出（`BROWSER.EXPORT_COMPARISON_FAILED`）；此时没有有效的比较结果，已验证文件仍可通过 `result.file.path` 读取。
