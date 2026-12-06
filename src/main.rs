mod terminal;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{Parser, ValueEnum};
use terminal::Terminal;
use video_rust_encoder::{self as encoder, Codec, Error, Options, Rate};

#[derive(Clone, Copy, ValueEnum)]
enum CodecArg {
    H264,
    Hevc,
    Av1,
}

#[derive(Parser)]
#[command(version, about = "批量压缩视频")]
struct Cli {
    /// 输入视频目录
    #[arg(short = 'i', long)]
    input_dir: PathBuf,
    /// 输出目录。省略时在源文件旁输出
    #[arg(short = 'o', long)]
    output_dir: Option<PathBuf>,
    /// 目标码率，如 1000K、2M
    #[arg(short = 'b', long, default_value = "1000K")]
    bitrate: String,
    /// 递归扫描子目录（默认）
    #[arg(short = 'r', long, conflicts_with = "no_recursive")]
    recursive: bool,
    /// 只扫描顶层目录
    #[arg(long)]
    no_recursive: bool,
    /// 强制使用软件编码
    #[arg(long)]
    cpu: bool,
    /// 目标视频编码格式
    #[arg(long, value_enum, default_value = "h264")]
    codec: CodecArg,
    /// 将因码率或采样收益跳过的视频原样复制
    #[arg(short = 'c', long)]
    copy_skipped: bool,
    /// 质量值（0–51），设置后优先使用 CRF
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=51))]
    crf: Option<u8>,
    /// 最低预估收益（百分比）
    #[arg(long, default_value_t = -10.0, allow_negative_numbers = true, value_parser = finite)]
    min_benefit: f64,
    /// 每轮采样点数上限
    #[arg(long, default_value_t = 5, value_parser = positive)]
    max_samples: usize,
    /// CRF 最大编码轮数
    #[arg(long, visible_alias = "crf-rounds", default_value_t = 1, value_parser = positive)]
    rounds: usize,
}

fn positive(value: &str) -> Result<usize, String> {
    value
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| "请输入正整数".to_owned())
}

fn finite(value: &str) -> Result<f64, String> {
    value
        .parse()
        .ok()
        .filter(|n: &f64| n.is_finite())
        .ok_or_else(|| "请输入有限数字".to_owned())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let rate = match cli.crf {
        Some(crf) => Rate::Crf(crf),
        None => match encoder::parse_bitrate(&cli.bitrate) {
            Ok(rate) => Rate::Bitrate(rate),
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::from(2);
            }
        },
    };
    if cli.rounds > 1 && cli.crf.is_none() {
        eprintln!("固定码率模式按 1 轮处理");
    }
    let options = Options {
        input_dir: cli.input_dir,
        output_dir: cli.output_dir,
        recursive: !cli.no_recursive,
        cpu: cli.cpu,
        codec: match cli.codec {
            CodecArg::H264 => Codec::H264,
            CodecArg::Hevc => Codec::Hevc,
            CodecArg::Av1 => Codec::Av1,
        },
        rate,
        copy_skipped: cli.copy_skipped,
        min_benefit: cli.min_benefit,
        max_samples: cli.max_samples,
        rounds: cli.rounds,
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&cancel);
    if let Err(error) = ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed)) {
        eprintln!("无法注册 Ctrl+C：{error}");
        return ExitCode::FAILURE;
    }
    let mut terminal = Terminal::new(&options, &cli.bitrate);
    let result = encoder::run(&options, &cancel, |event| terminal.event(event));
    terminal.end_progress();
    match result {
        Ok(summary) => {
            println!("\n{}", terminal::SEPARATOR);
            println!(
                "{}！\n  成功：{} 个（编码 {}，复制 {}，跳过 {}）\n  失败：{} 个",
                if summary.cancelled {
                    "已取消"
                } else {
                    "处理完成"
                },
                summary.encoded + summary.copied + summary.skipped,
                summary.encoded,
                summary.copied,
                summary.skipped,
                summary.failed
            );
            if summary.cancelled {
                ExitCode::from(130)
            } else {
                ExitCode::from(u8::from(summary.failed != 0))
            }
        }
        Err(Error::Cancelled) => {
            eprintln!("已取消");
            ExitCode::from(130)
        }
        Err(error) => {
            eprintln!("错误：{error}");
            ExitCode::FAILURE
        }
    }
}
