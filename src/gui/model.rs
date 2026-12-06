//! 纯数据层：把库的 Event 归并成界面要显示的状态。不依赖 Slint，便于单元测试。

use std::path::{Path, PathBuf};
use std::time::Duration;

use video_rust_encoder::{
    Codec, ErrorKind, Event, FinishReason, MediaInfo, Options, Outcome, PreviewFile, Rate,
};

pub const LOG_LIMIT: usize = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Pending = 0,
    Active = 1,
    Encoded = 2,
    Copied = 3,
    Skipped = 4,
    Failed = 5,
    Cancelled = 6,
}

#[derive(Clone, Debug)]
pub struct FileState {
    pub source: PathBuf,
    pub relative: PathBuf,
    pub bytes: u64,
    pub encode_output: PathBuf,
    pub exists: bool,
    pub kind: Kind,
    pub detail: String,
    pub progress: f32,
    pub output: Option<PathBuf>,
    pub log: Vec<String>,
    pub media: Option<MediaInfo>,
}

impl FileState {
    pub fn from_preview(file: PreviewFile) -> Self {
        let exists = file.encode_exists || file.copy_exists;
        Self {
            source: file.source,
            relative: file.relative_path,
            bytes: file.bytes,
            encode_output: file.encode_output,
            exists,
            kind: Kind::Pending,
            detail: if exists {
                "输出已存在，将跳过".into()
            } else {
                String::new()
            },
            progress: 0.0,
            output: None,
            log: Vec::new(),
            media: None,
        }
    }

    pub fn name(&self) -> String {
        file_name(&self.source)
    }

    pub fn folder(&self) -> String {
        match self.relative.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.display().to_string(),
            _ => "（顶层目录）".into(),
        }
    }

    pub fn status(&self) -> &'static str {
        match self.kind {
            Kind::Pending if self.exists => "已存在",
            Kind::Pending => "待处理",
            Kind::Active => "处理中",
            Kind::Encoded => "已编码",
            Kind::Copied => "已复制",
            Kind::Skipped => "已跳过",
            Kind::Failed => "失败",
            Kind::Cancelled => "已取消",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Probe = 0,
    Sampling = 1,
    Encoding = 2,
    Writing = 3,
}

#[derive(Clone, Debug)]
pub struct Sample {
    pub label: String,
    pub benefit: f32,
    pub ok: bool,
}

/// 当前文件的实时状态
#[derive(Clone, Debug, Default)]
pub struct Current {
    pub index: usize, // 0 基
    pub encoder: String,
    pub hardware: bool,
    pub stage: Option<Stage>,
    pub sampling_enabled: bool,
    pub round: usize,
    pub total_rounds: usize,
    pub position: f64,
    pub duration: Option<f64>,
    pub elapsed: Duration,
    pub samples: Vec<Sample>,
    pub estimate: String,
    pub estimate_warn: bool,
    pub sizes: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info = 0,
    Success = 1,
    Warning = 2,
    Error = 3,
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub text: String,
    pub level: Level,
}

#[derive(Default)]
pub struct Counts {
    pub encoded: usize,
    pub copied: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// 后台任务线程写入、界面定时器读取的共享状态
pub struct Batch {
    pub options: Options,
    pub bitrate_label: Option<String>,
    pub files: Vec<FileState>,
    pub current: Option<Current>,
    pub counts: Counts,
    pub finished: usize,
    pub status: String,
    /// 自上次同步后变化的文件下标
    pub dirty_files: Vec<usize>,
    /// 尚未交给界面的日志
    pub new_logs: Vec<LogEntry>,
    pub changed: bool,
    /// `run()` 返回后由任务线程写入
    pub result: Option<std::result::Result<video_rust_encoder::Summary, String>>,
}

impl Batch {
    pub fn new(options: Options, bitrate_label: Option<String>, files: Vec<FileState>) -> Self {
        Self {
            options,
            bitrate_label,
            files,
            current: None,
            counts: Counts::default(),
            finished: 0,
            status: "正在准备…".into(),
            dirty_files: Vec::new(),
            new_logs: Vec::new(),
            changed: true,
            result: None,
        }
    }

    pub fn progress(&self) -> f32 {
        let total = self.files.len().max(1) as f32;
        let partial = self
            .current
            .as_ref()
            .map(|c| self.files[c.index].progress)
            .unwrap_or(0.0);
        ((self.finished as f32 + partial) / total).clamp(0.0, 1.0)
    }

    fn log(&mut self, text: String, level: Level) {
        let index = self.current.as_ref().map(|c| c.index);
        for line in text
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
        {
            if let Some(i) = index {
                self.files[i].log.push(line.trim_start().to_owned());
            }
            self.new_logs.push(LogEntry {
                text: line.to_owned(),
                level,
            });
        }
    }

    fn mark(&mut self, index: usize) {
        if !self.dirty_files.contains(&index) {
            self.dirty_files.push(index);
        }
    }

    pub fn log_message(&mut self, text: impl Into<String>, level: Level) {
        self.log(text.into(), level);
        self.changed = true;
    }

    /// 处理一条来自 `run()` 的事件。
    pub fn apply(&mut self, event: Event) {
        self.changed = true;
        let text =
            video_rust_encoder::event_log(&event, &self.options, self.bitrate_label.as_deref());
        let level = match &event {
            Event::Warning(_) | Event::AttemptRestarted { .. } | Event::RoundStopped { .. } => {
                Level::Warning
            }
            Event::Estimate { skipped: true, .. } => Level::Warning,
            Event::Finished {
                outcome: Outcome::Failed,
                ..
            } => Level::Error,
            Event::Finished {
                outcome: Outcome::Encoded | Outcome::Copied,
                ..
            } => Level::Success,
            _ => Level::Info,
        };
        // Started 要先切换当前文件，日志才能归到正确的文件
        if let Event::Started { path, total, .. } = &event {
            self.start_file(path, *total);
        }
        if !text.is_empty() {
            self.log(text, level);
        }
        match event {
            Event::Ready { .. } => self.status = "FFmpeg 已就绪".into(),
            Event::DetectingHardware => self.status = "正在检测 GPU 编码器…".into(),
            Event::BatchReady {
                total,
                encoder,
                hardware,
            } => {
                self.status = if total == 0 {
                    "没有需要处理的视频".into()
                } else {
                    format!("共 {total} 个文件 · {}", encoder_label(&encoder, hardware))
                };
            }
            Event::Started { .. } => {}
            Event::Encoder { name, hardware } => {
                if let Some(c) = &mut self.current {
                    c.encoder = name;
                    c.hardware = hardware;
                    c.stage = Some(Stage::Probe);
                }
            }
            Event::FileProbed(info) => {
                if let Some(i) = self.current.as_ref().map(|c| c.index) {
                    self.files[i].media = Some(info);
                }
            }
            Event::AttemptRestarted { encoder, .. } => {
                if let Some(c) = &mut self.current {
                    let index = c.index;
                    *c = Current {
                        index,
                        encoder,
                        ..Current::default()
                    };
                    self.files[index].progress = 0.0;
                    self.mark(index);
                }
            }
            Event::Round { round, total } => {
                if let Some(c) = &mut self.current {
                    c.round = round;
                    c.total_rounds = total;
                    c.samples.clear();
                    c.estimate.clear();
                    c.estimate_warn = false;
                    c.position = 0.0;
                }
            }
            Event::Sampling { count } => {
                if let Some(c) = &mut self.current {
                    c.sampling_enabled = count > 0;
                    c.stage = Some(if count > 0 {
                        Stage::Sampling
                    } else {
                        Stage::Encoding
                    });
                }
            }
            Event::Sample {
                index,
                start,
                end,
                ratio,
                ..
            } => {
                if let Some(c) = &mut self.current {
                    let (benefit, ok) = match ratio {
                        Ok(r) => (((1.0 - r) * 100.0) as f32, true),
                        Err(_) => (0.0, false),
                    };
                    c.samples.push(Sample {
                        label: format!("#{index} {}", clock(start)),
                        benefit,
                        ok,
                    });
                    let _ = end;
                }
            }
            Event::Estimate {
                benefit,
                skipped,
                high_variance,
                promising,
            } => {
                if let Some(c) = &mut self.current {
                    let mut text = format!("预估收益 {benefit:.1}%");
                    if high_variance {
                        text.push_str(" · 采样差异较大，预估仅供参考");
                    }
                    if let Some((n, t)) = promising {
                        text.push_str(&format!(" · {n} 个采样点收益 ≥ {t:.1}%"));
                    }
                    text.push_str(if skipped {
                        " · 收益不足，跳过"
                    } else {
                        " · 继续转码"
                    });
                    c.estimate = text;
                    c.estimate_warn = high_variance || skipped;
                }
            }
            Event::Encoding { duration, .. } => {
                if let Some(c) = &mut self.current {
                    c.stage = Some(Stage::Encoding);
                    c.position = 0.0;
                    c.duration = duration;
                    c.elapsed = Duration::ZERO;
                }
            }
            Event::Progress {
                round,
                seconds,
                duration,
                elapsed,
            } => self.progress_event(round, seconds, duration, elapsed),
            Event::RoundDone {
                round,
                before,
                after,
                accepted,
                ..
            } => {
                if let Some(c) = &mut self.current {
                    let change = reduction(before, after);
                    let verdict = if accepted { "" } else { "（未采用）" };
                    c.sizes.push(format!(
                        "第 {round} 轮 {} → {}（{}{:.1}%）{verdict}",
                        size(before),
                        size(after),
                        if change >= 0.0 { "−" } else { "+" },
                        change.abs()
                    ));
                    c.position = c.duration.unwrap_or(c.position);
                    if round >= c.total_rounds {
                        c.stage = Some(Stage::Writing);
                    }
                }
            }
            Event::Bitrates { .. }
            | Event::RoundStopped { .. }
            | Event::CrfDone { .. }
            | Event::Warning(_) => {}
            Event::Finished {
                outcome,
                output,
                reason,
                error,
                ..
            } => self.finish_file(outcome, output, reason, error.map(|e| (e.kind, e.message))),
        }
    }

    fn start_file(&mut self, path: &Path, total: usize) {
        // 文件编号与预览一致；若扫描结果在开始后变化，则按路径查找
        let index = self
            .files
            .iter()
            .position(|f| f.source == path)
            .unwrap_or_else(|| {
                self.files.push(FileState {
                    source: path.to_owned(),
                    relative: PathBuf::from(file_name(path)),
                    bytes: path.metadata().map(|m| m.len()).unwrap_or(0),
                    encode_output: PathBuf::new(),
                    exists: false,
                    kind: Kind::Pending,
                    detail: String::new(),
                    progress: 0.0,
                    output: None,
                    log: Vec::new(),
                    media: None,
                });
                self.files.len() - 1
            });
        let _ = total;
        let file = &mut self.files[index];
        file.kind = Kind::Active;
        file.detail = String::new();
        file.progress = 0.0;
        file.log.clear();
        self.current = Some(Current {
            index,
            total_rounds: self.options.effective_rounds(),
            ..Current::default()
        });
        self.mark(index);
    }

    fn progress_event(
        &mut self,
        round: usize,
        seconds: f64,
        duration: Option<f64>,
        elapsed: Duration,
    ) {
        let Some(c) = &mut self.current else { return };
        c.position = seconds;
        c.duration = duration;
        c.elapsed = elapsed;
        c.stage = Some(Stage::Encoding);
        let rounds = c.total_rounds.max(1) as f64;
        let fraction = duration
            .filter(|d| *d > 0.0)
            .map(|d| (seconds / d).clamp(0.0, 1.0));
        if let Some(fraction) = fraction {
            // 多轮时把文件进度均分到各轮
            let overall = ((round.saturating_sub(1)) as f64 + fraction) / rounds;
            let index = c.index;
            self.files[index].progress = overall as f32;
            self.mark(index);
        }
    }

    fn finish_file(
        &mut self,
        outcome: Outcome,
        output: Option<PathBuf>,
        reason: Option<FinishReason>,
        error: Option<(ErrorKind, String)>,
    ) {
        let Some(current) = self.current.take() else {
            return;
        };
        let index = current.index;
        let file = &mut self.files[index];
        file.kind = match outcome {
            Outcome::Encoded => Kind::Encoded,
            Outcome::Copied => Kind::Copied,
            Outcome::Skipped => Kind::Skipped,
            Outcome::Failed => Kind::Failed,
            Outcome::Cancelled => Kind::Cancelled,
        };
        file.progress = if matches!(outcome, Outcome::Cancelled | Outcome::Failed) {
            file.progress
        } else {
            1.0
        };
        let after = output
            .as_ref()
            .and_then(|p| p.metadata().ok())
            .map(|m| m.len());
        file.detail = match (outcome, reason, &error) {
            (_, _, Some((_, message))) => first_line(message),
            (Outcome::Encoded, _, _) => match after {
                Some(after) => format!(
                    "{} → {}（−{:.1}%）",
                    size(file.bytes),
                    size(after),
                    reduction(file.bytes, after)
                ),
                None => "编码完成".into(),
            },
            (Outcome::Copied, Some(r), _) => format!("{}，已原样复制", reason_text(r)),
            (Outcome::Copied, None, _) => "已原样复制".into(),
            (Outcome::Skipped, Some(r), _) => reason_text(r).into(),
            (Outcome::Skipped, None, _) => "已跳过".into(),
            (Outcome::Cancelled, _, _) => "已取消，临时文件已清理".into(),
            (Outcome::Failed, _, None) => "失败".into(),
        };
        file.output = output;
        match outcome {
            Outcome::Encoded => self.counts.encoded += 1,
            Outcome::Copied => self.counts.copied += 1,
            Outcome::Skipped => self.counts.skipped += 1,
            Outcome::Failed => self.counts.failed += 1,
            Outcome::Cancelled => {}
        }
        if outcome != Outcome::Cancelled {
            self.finished += 1;
        }
        self.mark(index);
    }

    pub fn current_meta(&self) -> String {
        let Some(c) = &self.current else {
            return String::new();
        };
        let mut parts = vec![format!("第 {}/{} 个文件", c.index + 1, self.files.len())];
        if c.total_rounds > 1 && c.round > 0 {
            parts.push(format!("第 {}/{} 轮", c.round, c.total_rounds));
        }
        if !c.encoder.is_empty() {
            parts.push(encoder_label(&c.encoder, c.hardware));
        }
        parts.push(match self.options.rate {
            Rate::Crf(v) => format!("CRF {v}"),
            Rate::Bitrate(b) => format!("目标 {}", bitrate(b)),
        });
        if let Some(info) = self.files[c.index].media {
            if let Some(d) = info.duration {
                parts.push(format!("时长 {}", clock(d)));
            }
            if let Some(b) = info.video_bitrate {
                parts.push(format!("原始 {}", bitrate(b)));
            }
        }
        parts.join(" · ")
    }

    /// 进度文本和剩余时间（速度 = 已编码秒数 / 已用时间）
    pub fn current_progress(&self) -> (f32, String, String) {
        let Some(c) = &self.current else {
            return (0.0, String::new(), String::new());
        };
        match c.stage {
            Some(Stage::Probe) | None => (0.0, "正在探测…".into(), String::new()),
            Some(Stage::Sampling) => (
                0.0,
                format!("正在采样预估（已完成 {} 个采样点）", c.samples.len()),
                String::new(),
            ),
            Some(Stage::Writing) => (1.0, "正在写出文件…".into(), String::new()),
            Some(Stage::Encoding) => {
                let secs = c.elapsed.as_secs_f64();
                let speed = if secs > 0.0 { c.position / secs } else { 0.0 };
                match c.duration.filter(|d| *d > 0.0) {
                    Some(d) => {
                        let pos = c.position.min(d);
                        let eta = if speed > 0.0 {
                            format!("剩余 {}", clock((d - pos) / speed))
                        } else {
                            "剩余 --:--".into()
                        };
                        (
                            (pos / d) as f32,
                            format!("{} / {} · {:.2}×", clock(pos), clock(d), speed),
                            eta,
                        )
                    }
                    None => (
                        0.0,
                        format!("{} · {:.2}×（时长未知）", clock(c.position), speed),
                        String::new(),
                    ),
                }
            }
        }
    }
}

pub fn reason_text(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::OutputExists => "输出文件已存在",
        FinishReason::OutputPublishedConcurrently => "输出文件已由其他任务生成",
        FinishReason::LowBitrate => "原始码率已不高于目标",
        FinishReason::LowEstimatedBenefit => "预估压缩收益不足",
        FinishReason::NoActualBenefit => "实际压缩无收益",
    }
}

pub fn encoder_label(name: &str, hardware: bool) -> String {
    if name.is_empty() {
        return "—".into();
    }
    format!("{} {name}", if hardware { "GPU" } else { "CPU" })
}

pub fn codec_arg(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Av1 => "av1",
    }
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

pub fn size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GB", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB", b / 1024.0)
    }
}

pub fn bitrate(bps: u64) -> String {
    if bps >= 1_000_000 && bps.is_multiple_of(100_000) {
        format!("{}M", bps as f64 / 1_000_000.0)
    } else {
        format!("{}K", (bps as f64 / 1000.0).round())
    }
}

pub fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

pub fn reduction(before: u64, after: u64) -> f64 {
    if before == 0 {
        0.0
    } else {
        (1.0 - after as f64 / before as f64) * 100.0
    }
}

/// 把当前设置还原成等效的 CLI 命令
pub fn command_line(options: &Options, bitrate_text: &str) -> String {
    let quote = |p: &Path| {
        let s = p.display().to_string();
        if s.is_empty() || s.contains([' ', '\t', '"', '&', '(', ')']) || !s.is_ascii() {
            format!("\"{}\"", s.replace('"', "\\\""))
        } else {
            s
        }
    };
    let mut parts = vec![
        "video-rust-encoder".to_string(),
        "-i".into(),
        quote(&options.input_dir),
    ];
    if let Some(out) = &options.output_dir {
        parts.extend(["-o".into(), quote(out)]);
    }
    if !options.recursive {
        parts.push("--no-recursive".into());
    }
    if !matches!(options.codec, Codec::H264) {
        parts.extend(["--codec".into(), codec_arg(options.codec).into()]);
    }
    if options.cpu {
        parts.push("--cpu".into());
    }
    if options.copy_skipped {
        parts.push("-c".into());
    }
    match options.rate {
        Rate::Bitrate(_) => {
            if !bitrate_text.trim().eq_ignore_ascii_case("1000K") {
                parts.extend(["-b".into(), bitrate_text.trim().into()]);
            }
        }
        Rate::Crf(v) => {
            parts.extend(["--crf".into(), v.to_string()]);
            if options.rounds != 1 {
                parts.extend(["--rounds".into(), options.rounds.to_string()]);
            }
            if options.min_benefit != -10.0 {
                parts.extend(["--min-benefit".into(), format!("{}", options.min_benefit)]);
            }
            if options.max_samples != 5 {
                parts.extend(["--max-samples".into(), options.max_samples.to_string()]);
            }
        }
    }
    parts.join(" ")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropFeedback {
    Accept { dir: PathBuf, display: String },
    Reject { title: &'static str, detail: String },
}

/// 仅在“任务”(0)、“编码设置”(1)、“处理队列”(2) 且未打开详情弹窗时响应拖放
pub fn drop_page_active(page: i32, detail_open: bool) -> bool {
    matches!(page, 0..=2) && !detail_open
}

/// 评估悬停或放下的路径列表
pub fn evaluate_drop_paths(
    paths: &[PathBuf],
    running: bool,
    mut is_dir: impl FnMut(&Path) -> bool,
) -> Option<DropFeedback> {
    if paths.is_empty() {
        return None;
    }
    if running {
        return Some(DropFeedback::Reject {
            title: "无法更换输入目录",
            detail: "当前正在处理视频，请等待完成或停止后再拖入文件夹".into(),
        });
    }
    if paths.len() > 1 {
        return Some(DropFeedback::Reject {
            title: "一次只能拖入一个文件夹",
            detail: format!("当前拖入了 {} 个项目，请只选择一个文件夹", paths.len()),
        });
    }
    let path = &paths[0];
    if is_dir(path) {
        Some(DropFeedback::Accept {
            dir: path.clone(),
            display: path.display().to_string(),
        })
    } else {
        Some(DropFeedback::Reject {
            title: "请拖入文件夹",
            detail: "不支持直接拖入文件，请拖入包含视频的文件夹".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use video_rust_encoder::ErrorInfo;

    fn options(rate: Rate, rounds: usize) -> Options {
        Options {
            input_dir: PathBuf::from("in"),
            output_dir: None,
            recursive: true,
            cpu: false,
            codec: Codec::H264,
            rate,
            copy_skipped: false,
            min_benefit: -10.0,
            max_samples: 5,
            rounds,
        }
    }

    fn file(name: &str) -> FileState {
        FileState::from_preview(PreviewFile {
            source: PathBuf::from(name),
            relative_path: PathBuf::from(name),
            bytes: 1000,
            encode_output: PathBuf::from(format!("{name}.out.mp4")),
            copy_output: PathBuf::from(format!("{name}.out")),
            encode_exists: false,
            copy_exists: false,
        })
    }

    #[test]
    fn crf_rounds_split_progress_and_hardware_retry_resets() {
        let mut b = Batch::new(
            options(Rate::Crf(23), 2),
            None,
            vec![file("a.mp4"), file("b.mp4")],
        );
        b.apply(Event::Started {
            path: "a.mp4".into(),
            index: 1,
            total: 2,
        });
        b.apply(Event::Encoder {
            name: "h264_nvenc".into(),
            hardware: true,
        });
        b.apply(Event::Round { round: 2, total: 2 });
        b.apply(Event::Encoding {
            round: 2,
            duration: Some(100.0),
            audio_bitrate: None,
        });
        b.apply(Event::Progress {
            round: 2,
            seconds: 50.0,
            duration: Some(100.0),
            elapsed: Duration::from_secs(10),
        });
        assert!((b.files[0].progress - 0.75).abs() < 1e-6);
        assert!((b.progress() - 0.375).abs() < 1e-6);
        let (_, text, eta) = b.current_progress();
        assert!(text.contains("5.00×"), "{text}");
        assert_eq!(eta, "剩余 00:10");

        b.apply(Event::AttemptRestarted {
            index: 1,
            attempt: 2,
            encoder: "libx264".into(),
            error: ErrorInfo {
                kind: ErrorKind::Process,
                message: "boom".into(),
            },
        });
        assert_eq!(b.files[0].progress, 0.0);
        assert_eq!(b.current.as_ref().unwrap().encoder, "libx264");
        assert_eq!(b.files[0].kind, Kind::Active);
    }

    #[test]
    fn finish_reason_and_counts() {
        let mut b = Batch::new(
            options(Rate::Bitrate(1_000_000), 1),
            Some("1000K".into()),
            vec![file("a.mp4")],
        );
        b.apply(Event::Started {
            path: "a.mp4".into(),
            index: 1,
            total: 1,
        });
        b.apply(Event::Finished {
            index: 1,
            outcome: Outcome::Skipped,
            output: None,
            reason: Some(FinishReason::LowBitrate),
            error: None,
        });
        assert_eq!(b.files[0].kind, Kind::Skipped);
        assert_eq!(b.files[0].detail, "原始码率已不高于目标");
        assert_eq!(b.counts.skipped, 1);
        assert!(b.current.is_none());
        assert_eq!(b.progress(), 1.0);
        assert!(!b.files[0].log.is_empty());
    }

    #[test]
    fn command_line_matches_cli_flags() {
        let mut o = options(Rate::Crf(30), 2);
        o.input_dir = PathBuf::from("D:/视频 库");
        o.codec = Codec::Av1;
        o.cpu = true;
        o.recursive = false;
        assert_eq!(
            command_line(&o, ""),
            "video-rust-encoder -i \"D:/视频 库\" --no-recursive --codec av1 --cpu --crf 30 --rounds 2"
        );
        let o = options(Rate::Bitrate(2_000_000), 1);
        assert_eq!(command_line(&o, "2M"), "video-rust-encoder -i in -b 2M");
    }

    #[test]
    fn drop_only_active_on_task_encode_and_queue_pages() {
        for page in 0..=2 {
            assert!(drop_page_active(page, false));
            assert!(!drop_page_active(page, true));
        }
        for page in 3..=5 {
            assert!(!drop_page_active(page, false));
            assert!(!drop_page_active(page, true));
        }
        assert!(!drop_page_active(-1, false));
    }

    #[test]
    fn evaluate_drop_paths_accepts_only_single_directory_when_idle() {
        assert_eq!(evaluate_drop_paths(&[], false, |_| true), None);

        let dir = PathBuf::from("D:/Videos");
        assert_eq!(
            evaluate_drop_paths(std::slice::from_ref(&dir), false, |p| p == dir),
            Some(DropFeedback::Accept {
                dir: dir.clone(),
                display: dir.display().to_string(),
            })
        );

        assert_eq!(
            evaluate_drop_paths(std::slice::from_ref(&dir), true, |_| true),
            Some(DropFeedback::Reject {
                title: "无法更换输入目录",
                detail: "当前正在处理视频，请等待完成或停止后再拖入文件夹".into(),
            })
        );

        let file = PathBuf::from("D:/Videos/clip.mp4");
        assert_eq!(
            evaluate_drop_paths(std::slice::from_ref(&file), false, |_| false),
            Some(DropFeedback::Reject {
                title: "请拖入文件夹",
                detail: "不支持直接拖入文件，请拖入包含视频的文件夹".into(),
            })
        );

        let two = vec![PathBuf::from("D:/A"), PathBuf::from("D:/B")];
        assert_eq!(
            evaluate_drop_paths(&two, false, |_| true),
            Some(DropFeedback::Reject {
                title: "一次只能拖入一个文件夹",
                detail: "当前拖入了 2 个项目，请只选择一个文件夹".into(),
            })
        );
    }
}
