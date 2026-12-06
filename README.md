# video-rust-encoder

基于 Rust 与 FFmpeg 的跨平台批量视频压缩工具，同时提供命令行工具（`video-rust-encoder`）、[Slint](https://slint.dev) 原生桌面界面（`video-rust-encoder-gui`）以及可复用的 Rust 转码核心库（`video_rust_encoder`）。支持 H.264、HEVC（H.265）与 AV1 编码，具备 GPU 硬件加速自动回退与多轮智能采样 CRF 压缩能力。

## 目录

- [核心特性](#核心特性)
- [环境依赖（FFmpeg / FFprobe）](#环境依赖ffmpeg--ffprobe)
- [从源码构建](#从源码构建)
- [命令行使用（CLI）](#命令行使用cli)
- [图形界面（GUI）](#图形界面gui)
- [转码策略与输出规则](#转码策略与输出规则)
- [作为 Rust 库复用与项目结构](#作为-rust-库复用与项目结构)
- [开源协议](#开源协议)

## 核心特性

- **CLI / GUI 共享核心**：命令行与桌面端直接调用同一套 Rust 转码库，文件扫描、编码器探测、采样决策、输出命名与中文日志文案完全一致；桌面端使用 Slint 原生渲染，不依赖 WebView。
- **多编码格式与硬件加速自动回退**：支持 `h264`、`hevc`、`av1`。未指定 `--cpu` 时按平台顺序探测硬件编码器并通过短试编码验证可用性，不可用或编码出错时自动回退到同格式 CPU 软件编码器：
  - **Windows**：`NVENC` → `QSV` → `AMF`
  - **Linux**：`NVENC` → `QSV` → `AMF` → `VAAPI`（`/dev/dri/renderD128`）
  - **macOS**：`VideoToolbox`
  - **CPU 软件编码**：H.264 使用 `libx264`，HEVC 使用 `libx265`，AV1 优先 `libaom-av1` 其次 `libsvtav1`
- **固定码率 & 多轮智能采样 CRF**：
  - **固定码率模式**（默认 `1000K`）：自动对比源视频码率，低于或等于目标码率时直接跳过（可选原样复制）。
  - **CRF 恒定质量模式**（`0–51`）：正式编码前按视频时长抽取均匀分布片段进行试编码，按大小加权预估压缩收益；支持多轮迭代压缩（`--rounds`），第 2 轮起音频流无损复制（`-c:a copy`），每轮仅采纳体积更小的产物，首轮实测无收益时原样复制源文件。
- **安全的输出规划与中断清理**：
  - 扫描支持 `.mp4`、`.mkv`、`.avi`、`.mov`、`.flv`、`.webm`、`.wmv`、`.m4v`（扩展名不区分大小写）。
  - 支持指定输出目录（保留相对目录结构，且自动排除输入目录内的输出目录）或原地 `_compressed` 输出；已有目标文件自动跳过；不同格式同名文件自动带源扩展名避让（如 `clip.mkv.mp4`）。
  - 转码与复制均先写入 `.reencoder-*` 临时文件，完成后原子提交，避免破坏现有输出；CLI 按 `Ctrl+C` 或 GUI 点击停止 / 关闭窗口时立即中止 FFmpeg 子进程并清理本次临时文件；单个文件失败不影响批次中其余文件。

## 环境依赖（FFmpeg / FFprobe）

Windows、macOS 和 Linux 使用相同的工具查找顺序：

1. 当前进程的 `PATH` 环境变量目录；
2. 可执行文件同级目录下的 `ffmpeg_bin`（Cargo Release 构建对应 `target/release/ffmpeg_bin`）。

程序会分别查找 `ffmpeg` 和 `ffprobe`（Windows 文件名带 `.exe`），并通过 `-version` 验证是否可执行。

缺少工具时，请打开 [FFmpeg 官方下载页](https://ffmpeg.org/download.html) 获取对应系统与架构的预编译版本，然后任选以下方式放置：

- 安装并添加到系统 `PATH`；或
- 解压后将 `ffmpeg` 与 `ffprobe` 可执行文件**直接平铺复制**到可执行文件旁的 `ffmpeg_bin` 目录（如果压缩包内含 `bin/` 子目录，不要保留多层子目录）。

在 macOS 或 Linux 上若缺少执行权限，请在工具目录运行：

```sh
chmod +x ffmpeg ffprobe
```

## 从源码构建

### 构建准备

- 需要 Rust / Cargo 工具链（项目使用 Rust `edition = "2024"`，建议使用最新稳定版 Rust）。
- **Linux 构建 GUI** 需要系统提供 X11 或 Wayland 开发库，以及 `xkbcommon`、`fontconfig`；文件夹选择对话框通过 XDG 桌面门户（`xdg-desktop-portal`）打开。

### 构建命令

```sh
# 同时构建命令行与图形界面（默认启用 gui 特性）
cargo build --release --locked

# 仅构建命令行工具（不引入 Slint 等 GUI 依赖）
cargo build --release --locked --no-default-features
```

- 构建产物位于 `target/release/`：
  - 命令行：`video-rust-encoder`（Windows 为 `video-rust-encoder.exe`）
  - 图形界面：`video-rust-encoder-gui`（Windows 为 `video-rust-encoder-gui.exe`）
- **GUI 样式**：Windows 与 Linux 默认使用 WinUI 3 风格（`fluent`），macOS 默认使用 `cupertino`。构建时可通过环境变量 `SLINT_STYLE` 覆盖，例如：

```sh
SLINT_STYLE=fluent cargo build --release --locked
```

## 命令行使用（CLI）

### 快速示例

```sh
# 查看完整参数帮助
cargo run --release -- --help

# 使用 CPU 将目录视频压缩为 2M 码率 H.264
cargo run --release -- -i ./videos -o ./output --cpu --codec h264 -b 2M

# 使用 HEVC + CRF 28 进行最多 2 轮智能采样压缩
cargo run --release -- -i ./videos -o ./output --codec hevc --crf 28 --rounds 2

# 省略 -o 时在源文件旁生成 *_compressed 输出
cargo run --release -- -i ./videos --codec av1 --crf 30

# 仅扫描顶层目录，并将低码率/预估无收益的文件原样复制
cargo run --release -- -i ./videos -o ./output --no-recursive --copy-skipped
```

### 参数说明

| 参数 | 说明 | 默认值 / 约束 |
|---|---|---|
| `-i, --input-dir <PATH>` | 输入视频目录 | **必填** |
| `-o, --output-dir <PATH>` | 输出目录（保留相对目录结构） | 可选；省略时在源文件旁输出 |
| `-b, --bitrate <RATE>` | 目标视频码率，支持 `K`、`M` 后缀或纯 bps | `1000K` |
| `--codec <CODEC>` | 目标视频编码格式：`h264`、`hevc`、`av1` | `h264` |
| `--cpu` | 强制使用 CPU 软件编码，跳过硬件探测 | 关闭（默认优先硬件加速） |
| `--crf <0..=51>` | CRF 恒定质量值；设置后优先采用 CRF 模式 | 未设置（默认固定码率模式） |
| `--rounds <N>` | CRF 最大编码轮数（别名 `--crf-rounds`） | `1`（正整数；固定码率模式始终为 1 轮） |
| `--min-benefit <PCT>` | CRF 采样最低预估收益百分比（负值允许体积略增） | `-10`（有限数字） |
| `--max-samples <N>` | CRF 每轮采样点数上限（对所有时长档位生效） | `5`（正整数） |
| `-r, --recursive` | 递归扫描子目录（与 `--no-recursive` 互斥） | 默认开启 |
| `--no-recursive` | 只扫描输入目录顶层 | 关闭 |
| `-c, --copy-skipped` | 将因低码率或采样收益不足跳过的视频原样复制 | 关闭 |
| `-h, --help` / `-V, --version` | 显示帮助或版本信息 | — |

### 退出码

| 退出码 | 含义 |
|---|---|
| `0` | 批次正常完成，且无失败文件 |
| `1` | 运行出错或批次中存在失败文件 |
| `2` | 命令行参数错误或码率格式无效 |
| `130` | 用户取消（`Ctrl+C`） |

## 图形界面（GUI）

通过 Cargo 直接启动或在构建后运行 `video-rust-encoder-gui`：

```sh
cargo run --release --bin video-rust-encoder-gui
```

### 页面功能概览

- **任务**：配置输入/输出目录、递归扫描与复制跳过开关，即时预览扫描结果与文件数量；点击文件可按需调用 FFprobe 查看音视频码率与时长详情。在**任务**、**编码设置**、**处理队列**页面可直接将文件夹拖入窗口设为输入目录（Linux 原生 Wayland 会话请使用“浏览…”按钮）。
- **编码设置**：在 H.264、HEVC / H.265、AV1 之间切换，控制硬件加速与编码器即时检测；配置固定码率（含常用预设按钮）或 CRF 滑块与推荐区间、多轮与智能采样参数，并可一键复制等效 CLI 命令。
- **处理队列**：展示整体进度条与已编码 / 已复制 / 已跳过 / 失败计数、当前文件的处理阶段与采样压缩率分布、实时速度与预计剩余时间，支持按状态筛选及随时停止任务。
- **日志**：展示与 CLI 一致的彩色处理日志（最多保留最近 5000 行），支持关键词过滤、复制全部与清空。
- **环境**：检查 `ffmpeg` / `ffprobe` 路径、版本与来源，提供官方下载页和工具目录快捷打开按钮，并可测试当前编码配置的可用硬件编码器。
- **偏好设置**：切换外观颜色模式（跟随系统 / 浅色 / 深色）、设置在批次正常完成且写出文件后自动打开输出目录。

### 设置持久化路径

GUI 会自动保存界面参数与目录设置到系统配置目录：

- **Windows**：`%APPDATA%\video-rust-encoder\gui.json`
- **macOS**：`~/Library/Application Support/video-rust-encoder/gui.json`
- **Linux**：`$XDG_CONFIG_HOME/video-rust-encoder/gui.json`（未设置时为 `~/.config/video-rust-encoder/gui.json`）

## 转码策略与输出规则

### 编码参数

- **像素格式**：常规编码器输出 `yuv420p`；Linux VAAPI 使用 `-vf format=nv12,hwupload`。
- **音频处理**：第 1 轮编码为 AAC，沿用探测到的源音频码率，缺失时回退为 `128K`（无音频流输入也能正常完成）；多轮 CRF 从第 2 轮起使用 `-c:a copy` 无损复制音频。
- **CRF / 质量映射**：

| 后端 | 编码器 | 质量参数 |
|---|---|---|
| CPU 软件 | `libx264` / `libx265` / `libsvtav1` | `-crf <crf>` |
| CPU 软件 | `libaom-av1` | `-b:v 0 -crf <crf>` |
| NVIDIA NVENC | `*_nvenc` | `-rc vbr -b:v 0 -cq <crf>` |
| Intel QSV | `*_qsv` | `-global_quality <crf>` |
| AMD AMF | `*_amf` | `-rc cqp -qp_i <crf> -qp_p <crf>` |
| Apple VideoToolbox | `*_videotoolbox` | `-q:v <100 - crf * 99 / 51>` |
| Linux VAAPI | `*_vaapi` | `-qp <crf>` |

### CRF 智能采样分档

每轮 CRF 编码前，根据当前输入的时长均匀抽取片段试编码（单片段超时 120 秒，实际采样数不超过 `--max-samples`）：

| 视频时长 | 计划采样数 | 单片段时长上限 |
|---|---|---|
| `< 30 秒`或时长未知 | `0`（直接转码） | — |
| `30 – 60 秒` | `1` | `min(10s, 时长 × 30%)` |
| `1 – 3 分钟` | `2` | `min(15s, 时长 × 20%)` |
| `3 – 10 分钟` | `3` | `min(20s, 时长 × 15%)` |
| `10 – 30 分钟` | `4` | `min(25s, 时长 × 10%)` |
| `≥ 30 分钟` | `5` | `min(30s, 时长 × 5%)` |

- 预估收益按原始采样估算大小加权计算。若各采样压缩比标准差 `> 0.15` 且 `min_benefit > -10`，跳过阈值会下调 `15` 个百分点；若存在至少 1 个高收益片段（`≥ min_benefit + 30%`）或至少 2 个良好收益片段（`≥ min_benefit + 10%`），仍会继续进行实际压缩测试。
- 若全部采样失败，程序会发出警告并继续尝试完整编码。

### 输出命名规则

- **指定输出目录（`-o`）**：在输出目录内保持相对子目录结构；转码产物扩展名统一为 `.mp4`，原样复制保留源扩展名。
- **省略输出目录**：在源文件同目录生成 `*_compressed.mp4`（复制文件保留原扩展名）。
- **重名冲突避让**：若同目录存在同名但不同格式的视频（如 `clip.mp4` 与 `clip.mkv`），需要避让的转码结果会保留源扩展名（如 `clip.mkv.mp4` 或 `clip.mkv_compressed.mp4`）。
- **已有文件跳过**：当目标转码路径或复制路径已存在时自动跳过，避免重复压缩或覆盖。

## 作为 Rust 库复用与项目结构

核心转码与扫描能力通过库 crate `video_rust_encoder`（`src/lib.rs`）导出，主要公开接口包括：

- `Options` / `Codec` / `Rate` / `parse_bitrate`：参数建模与校验（`Options::validate()`）。
- `preview(&options, &cancel)`：只读目录扫描与输出冲突规划，返回 `PreviewFile` 列表。
- `check_environment(&cancel)` / `probe_encoder(...)` / `probe_file(...)`：FFmpeg 环境检测、编码器试编探测与单文件元数据探测。
- `run(&options, &cancel, emit)`：执行批次转码并通过 `Event` 回调输出结构化进度、采样与结果事件，配合 `event_log` 生成一致的日志文本。

### 目录结构

```text
.
├── Cargo.toml           # 包配置与 gui 可选特性
├── build.rs             # Slint UI 编译脚本（样式选择）
├── LICENSE              # GNU GPL v3.0 协议文本
├── src/
│   ├── lib.rs           # 转码核心库、扫描规划与公开事件 API
│   ├── main.rs          # CLI 参数解析与退出码处理
│   ├── terminal.rs      # 终端进度条与日志输出
│   ├── media.rs         # FFprobe 元数据解析、编码器探测与 FFmpeg 参数构建
│   ├── crf.rs           # CRF 采样窗口分配与收益预估
│   ├── process.rs       # FFmpeg/FFprobe 查找、子进程执行与进度解析
│   ├── log.rs           # 共享日志文案格式化
│   └── gui/             # Slint 桌面端控制器、队列状态模型、拖拽与配置持久化
└── ui/                  # Slint 界面布局、主题与页面组件
```

## 开源协议

本项目基于 **GNU General Public License v3.0（`GPL-3.0-only`）** 开源，完整协议条款见 [LICENSE](LICENSE)。

桌面图形界面使用 [Slint](https://slint.dev) 构建，遵循其 GPL-3.0 开源分发条款。
