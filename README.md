# video-rust-encoder

Rust 命令行工具，调用 FFmpeg 批量压缩 H.264、HEVC 和 AV1 视频。转码核心也可作为 Rust 库复用。

## 构建和运行

从源码构建需要 Rust/Cargo。Windows、macOS 和 Linux 使用相同的 FFmpeg 查找顺序。程序先查当前进程的 `PATH`，再查可执行文件旁的 `ffmpeg_bin`。FFmpeg 和 FFprobe 分别查找，并通过 `-version` 验证。

缺少工具时，按终端提示打开 [FFmpeg 官方下载页](https://ffmpeg.org/download.html)，选择对应系统与架构的预编译版本。把解压后的 `ffmpeg` 和 `ffprobe`（Windows 文件名带 `.exe`）直接放到提示的 `ffmpeg_bin`，或安装到 `PATH`。Cargo Release 的工具目录是 `target/release/ffmpeg_bin`。macOS 或 Linux 上如需赋予执行权限，在工具目录运行 `chmod +x ffmpeg ffprobe`。

```sh
cargo build --release --locked
cargo run --release -- --help
cargo run --release -- -i ./videos -o ./output --cpu --codec h264 -b 2M
cargo run --release -- -i ./videos -o ./output --codec hevc --crf 28 --rounds 2
```

构建产物位于 `target/release`，Windows 上为 `video-rust-encoder.exe`，macOS 和 Linux 上为 `video-rust-encoder`。

默认递归扫描，`--no-recursive` 只扫描顶层。指定输出目录时保留相对目录结构。省略输出目录时使用 `_compressed` 后缀，已有结果会被跳过。输出目录位于输入目录内时会排除其内容。按 Ctrl+C 可以取消本次转码。

编码结果使用 MP4 容器和 `.mp4` 扩展名。同目录内不同格式的文件如果同名，其中需要避让的结果会带上源扩展名，例如 `clip.mkv.mp4`。原样复制保留源扩展名。`--copy-skipped` 可以复制因低码率或预估无收益而跳过的输入。CRF 首轮实际压缩无收益时会原样复制。

`--max-samples` 对所有时长档位生效。未指定 `--cpu` 时，程序尝试启动可用的硬件编码器。硬件编码失败时，如果有同格式的软件编码器，程序会重试。

退出码 `0` 表示批次正常完成，`1` 表示运行错误或存在失败文件，`2` 表示参数错误，`130` 表示用户取消。

## 图形界面

同一次构建还会生成图形界面 `video-rust-encoder-gui`（Windows 上为 `.exe`）。它直接调用同一个转码库，和命令行共用 `ffmpeg_bin`，处理结果与命令行一致。界面用 [Slint](https://slint.dev) 原生渲染，不依赖 WebView。

```sh
cargo run --release --bin video-rust-encoder-gui
cargo build --release --no-default-features   # 只构建命令行
```

- 样式：Windows 和 Linux 默认使用 WinUI3 风格（`fluent`），macOS 使用 `cupertino`。构建时可用环境变量 `SLINT_STYLE` 覆盖。
- Linux 构建需要系统提供 X11 或 Wayland 开发库，以及 xkbcommon、fontconfig。文件夹选择对话框通过 XDG 桌面门户（xdg-desktop-portal）打开。
- 在“任务”、“编码设置”、“处理队列”页面，可直接将文件夹拖入窗口设为输入目录（Linux 原生 Wayland 会话暂需使用“浏览…”按钮）。
- 设置保存在系统配置目录下的 `video-rust-encoder/gui.json`。
- 界面代码在 `ui/`（布局与样式）和 `src/gui/`（事件归并、后台线程、设置）。
