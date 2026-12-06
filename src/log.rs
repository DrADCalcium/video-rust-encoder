use std::fmt::Write;
use std::path::Path;

use crate::{Codec, Event, FinishReason, Options, Outcome, Rate};

pub const SEPARATOR: &str = "============================================================";

fn reason_label(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::OutputExists => "输出文件已存在",
        FinishReason::OutputPublishedConcurrently => "输出文件已由其他任务生成",
        FinishReason::LowBitrate => "原始码率已低于或等于目标",
        FinishReason::LowEstimatedBenefit => "预估压缩收益不足",
        FinishReason::NoActualBenefit => "首轮实际压缩无收益",
    }
}
pub fn event_log(event: &Event, options: &Options, bitrate_label: Option<&str>) -> String {
    let mut text = String::new();
    macro_rules! println { ($($arg:tt)*) => {{ let _ = writeln!(text, $($arg)*); }} }
    macro_rules! print { ($($arg:tt)*) => {{ let _ = write!(text, $($arg)*); }} }
    match event {
        Event::Ready { ffmpeg } => println!("✓ FFmpeg 已就绪：{}", ffmpeg.display()),
        Event::DetectingHardware => println!("\n正在检测 GPU 编码器..."),
        Event::BatchReady {
            total,
            encoder,
            hardware,
        } => {
            if *hardware {
                let brand = if encoder.ends_with("_nvenc") {
                    "NVIDIA NVENC"
                } else if encoder.ends_with("_qsv") {
                    "Intel QSV"
                } else if encoder.ends_with("_amf") {
                    "AMD AMF"
                } else if encoder.ends_with("_videotoolbox") {
                    "Apple VideoToolbox"
                } else {
                    "VAAPI"
                };
                println!(
                    "✓ 检测到 GPU 编码器：{brand} {} ({encoder})",
                    codec_label(options.codec)
                );
            } else if *total > 0 && !options.cpu {
                println!("⚠ 未检测到可用的 GPU 编码器，将使用 CPU 编码");
            }
            println!("找到 {total} 个视频文件\n{SEPARATOR}");
        }
        Event::Started { path, index, total } => {
            println!("\n[{index}/{total}]\n\n正在处理：{}", filename(path));
        }
        Event::Encoder { name, hardware } => {
            let device = if *hardware { "GPU" } else { "CPU" };
            println!(
                "  使用编码器：{device} - {name}\n  编码格式：{}",
                codec_label(options.codec)
            );
            match options.rate {
                Rate::Crf(crf) if options.rounds > 1 => println!(
                    "  码率控制：CRF 模式（CRF={crf}，最大轮数={}）",
                    options.rounds
                ),
                Rate::Crf(crf) => println!("  码率控制：CRF 模式（CRF={crf}）"),
                Rate::Bitrate(_) => println!("  码率控制：固定码率模式"),
            }
        }
        Event::Bitrates { original, target } => {
            if let Some(original) = original {
                println!(
                    "  原始视频码率：{original} bps（{:.0}K）",
                    *original as f64 / 1000.0
                );
            }
            if let Some(label) = bitrate_label {
                println!("  目标视频码率：{target} bps（{label}）");
            } else {
                println!("  目标视频码率：{target} bps");
            }
        }
        Event::Round { round, total } if *total > 1 => {
            println!("  ── 第 {round}/{} 轮评估与压缩 ──", total);
        }
        Event::Round { .. } => {}
        Event::Sampling { count: 0 } => println!("  ℹ️ 短视频或时长未知，直接进行转码"),
        Event::Sampling { count } => println!("  🔍 开始 CRF 采样预估（{count} 个采样点）..."),
        Event::Sample {
            index,
            count,
            start,
            end,
            ratio,
        } => {
            print!("    采样 {index}/{count}：{start:.1}s ~ {end:.1}s | ");
            match ratio {
                Ok(ratio) => {
                    println!("压缩率：{ratio:.2}（收益：{:.1}%）", (1.0 - ratio) * 100.0)
                }
                Err(error) => println!("✗ 失败：{}", error.message),
            }
        }
        Event::Estimate {
            benefit,
            skipped,
            high_variance,
            promising,
        } => {
            if *high_variance {
                println!("  ⚠ 采样结果差异较大，预估仅供参考");
            }
            if let Some((count, threshold)) = promising {
                println!(
                    "  ℹ️ 发现 {count} 个高收益采样点（≥ {threshold:.1}%），将进行实际压缩测试"
                );
            }
            let ratio = 1.0 - benefit / 100.0;
            if *skipped {
                println!(
                    "  ⏭ 预估收益过低：{benefit:.1}%（压缩率：{ratio:.2}），跳过本轮及后续轮次"
                );
            } else {
                println!(
                    "  ✓ 预估收益：{benefit:.1}%（压缩率：{ratio:.2}）\n  ✓ 预估值得转码，继续处理"
                );
            }
        }
        Event::Encoding {
            duration,
            audio_bitrate,
            ..
        } => {
            if let Some(bitrate) = audio_bitrate {
                println!("  检测到音频码率：{bitrate}");
            }
            if let Some(duration) = duration {
                println!("  视频总时长：{duration:.1}s");
            }
        }
        Event::CrfDone {
            rounds,
            before,
            after,
        } if options.rounds > 1 => {
            println!(
                "  📊 多轮处理完成：有效压缩 {rounds}/{} 轮，累计体积减少：{:.1}%（{:.2} MB → {:.2} MB）",
                options.rounds,
                reduction(*before, *after),
                mb(*before),
                mb(*after)
            );
        }
        Event::CrfDone { .. } => {}
        Event::Finished {
            outcome,
            output,
            reason,
            error,
            ..
        } => {
            let label = match outcome {
                Outcome::Encoded => "✓ 编码完成",
                Outcome::Copied => "✓ 复制完成",
                Outcome::Skipped => "✓ 跳过",
                Outcome::Failed => "✗ 编码失败",
                Outcome::Cancelled => "已取消当前文件",
            };
            let detail = output.as_deref().map(filename);
            print!("  {label}");
            if let Some(reason) = reason {
                print!("：{}", reason_label(*reason));
            }
            if let Some(path) = detail {
                print!(" {path}");
            }
            if let Some(error) = error {
                print!("：{}", error.message);
            }
        }
        Event::Warning(message) => println!("  {message}"),
        Event::AttemptRestarted { encoder, error, .. } => {
            println!("  硬件编码失败，将使用 {encoder} 重试：{}", error.message);
        }
        Event::RoundStopped {
            round,
            reason: FinishReason::NoActualBenefit,
        } => {
            println!("  第 {round} 轮压缩无收益，停止后续轮次");
        }
        Event::RoundDone {
            round,
            before,
            after,
            ..
        } => {
            let original = if *round == 1 { "原始" } else { "上轮" };
            println!(
                "  {original}文件大小：{:.2} MB\n  压缩文件大小：{:.2} MB",
                mb(*before),
                mb(*after)
            );
            let benefit = reduction(*before, *after);
            if benefit < 0.0 {
                println!("  体积增加：{:.1}%", -benefit);
            } else {
                println!("  体积减少：{benefit:.1}%");
            }
        }
        Event::FileProbed(_) | Event::Progress { .. } | Event::RoundStopped { .. } => {}
    }
    text.trim_end_matches('\n').to_owned()
}

fn codec_label(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "H.264",
        Codec::Hevc => "HEVC (H.265)",
        Codec::Av1 => "AV1",
    }
}

fn filename(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn reduction(before: u64, after: u64) -> f64 {
    if before == 0 {
        0.0
    } else {
        (1.0 - after as f64 / before as f64) * 100.0
    }
}
