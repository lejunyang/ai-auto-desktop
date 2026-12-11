# assist 视频流：编码器探测、缓存与失败回退

`aad assist` 的视频编码由宿主自备的 ffmpeg 完成。启动时先找 ffmpeg（`--ffmpeg PATH` → `AAD_FFMPEG` → PATH），
再对每种视频编码按候选顺序试编，选中能逐帧输出的编码器。本文说明试编规则、探测缓存的位置与失效条件，
以及缓存选中的编码器真正开流失败时如何回退。

## 试编规则

- 候选顺序：`--encoder` 为该编码指定的编码器按给出顺序在前；没指定时用内置列表（先硬件后软件）。只考虑
  `ffmpeg -encoders` 实际列出的编码器。
- 试编送两张 256×256 的小图：**第一帧必须编出来后才能送第二帧**，且第一帧必须是关键帧。会攒帧的编码器
  （Media Foundation 的 H.264 要等输入结束才吐帧）因此落选。
- 等待上限：硬件编码器第一帧 15 秒、第二帧 5 秒；软件编码器每帧 1 秒。软件编码器要跟上实时屏幕，不能等
  太久。
- SVT-AV1 1.4.1 的低延迟预测结构（`pred-struct=1`）仍要攒够 8 帧才出第一帧，`lookahead=0`、
  `hierarchical-levels`、`enable-tpl-la` 都不能让它逐帧输出（Linux ffmpeg 5.1.9 搭配 SVT-AV1 1.4.1
  实测：8 帧 mini-GOP，第一帧要等满 8 帧）。因此 `libsvtav1` 仍保留为 AV1 候选，但软件试编只等 1 秒，超时
  错误会写明等待的毫秒数以及“每帧必须在下一张图片送入前编出、不能扣帧”。逐帧输出的 AV1 编码器是
  `libaom-av1`。

## 探测缓存

探测结果缓存在用户缓存目录下的单个文件：

| 系统 | 路径 |
|---|---|
| Linux | `$XDG_CACHE_HOME/ai-auto-desktop/assist-video-probe.json`，`XDG_CACHE_HOME` 未设置时为 `~/.cache/...` |
| macOS | `~/Library/Caches/ai-auto-desktop/assist-video-probe.json` |
| Windows | `%LOCALAPPDATA%\ai-auto-desktop\assist-video-probe.json` |

缓存键覆盖所有会改变探测结果的输入：

- aad 版本（`CARGO_PKG_VERSION`）；
- ffmpeg 的规范绝对路径、文件大小、mtime（纳秒）；
- `--codecs` 选中的视频编码及每种编码的候选顺序（受 `--encoder` 影响）；
- 全部影响试编的 `Settings`：quality、bitrate、gop、preset、chroma444、额外 ffmpeg 参数、fps、
  最大宽高。

行为约定：

- **命中时不启动任何 ffmpeg 进程**：连 `locate` 的 `-version` 和 `-encoders` 都不运行，直接用缓存里的
  ffmpeg 路径/版本与选中的编码器。
- 缓存文件读不出、JSON 损坏、字段缺失、ffmpeg 元数据取不到（路径不存在等）都按未命中处理，照常探测。
- 缓存目录建不出或文件写不进只影响下次是否还要探测，不影响本次 `assist`。
- `--probe-video` 强制重新探测并重写缓存；报告里的 `cache` 字段给出路径、`hit` 与 `refreshed`，普通启动的
  announce 里也带 `cache.path` 和 `cache.hit`。

## 开流失败的回退

试编通过只说明编码器能启动并逐帧输出；真正开流时仍可能失败（驱动/硬件被占用、会话限制等）。分享端
video pipeline 的 Frames 错误路径会：

1. 删除探测缓存（下次启动重新探测，不再信任这次的选择）；
2. 把失败的编码器记为失败，按该编码的候选顺序试下一个，跳过所有已失败的候选（试编成功的候选仍可再试）；
3. 选中下一个能通过试编的编码器，更新所有查看端共享的选择，用最后一张原始画面重新开流；
4. 该编码没有剩余候选时退回图片：视频模式退回 WebP（`--codecs` 里第一个非视频编码），自适应退回 tiles。

错误消息会说明正在改试哪个编码器（`...; trying <encoder> instead`），全部失败时说明已退回图片。
