use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::Value;

use crate::process::{self, Tools};
use crate::{Codec, Error, MediaInfo, Rate, Result, crf::Segment};

pub(crate) fn metadata(ffprobe: &Path, path: &Path, cancel: &AtomicBool) -> Result<MediaInfo> {
    let args = [
        "-v".into(),
        "error".into(),
        "-show_entries".into(),
        "format=duration,bit_rate:stream=codec_type,duration,bit_rate:stream_tags=DURATION".into(),
        "-of".into(),
        "json".into(),
        "-i".into(),
        path.as_os_str().into(),
    ];
    let bytes = process::capture(ffprobe, &args, cancel, Duration::from_secs(30))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|err| Error::Message(format!("无法读取 FFprobe 元数据：{err}")))?;
    let stream = |kind: &str| {
        value["streams"]
            .as_array()?
            .iter()
            .find(|stream| stream["codec_type"] == kind)
    };
    let video = stream("video").ok_or_else(|| Error::Message("输入没有视频流".into()))?;
    let duration = |field: &Value| number::<f64>(field).filter(|n| n.is_finite() && *n > 0.0);
    let video_duration = duration(&value["format"]["duration"])
        .or_else(|| duration(&video["duration"]))
        .or_else(|| tagged_duration(&video["tags"]["DURATION"]));
    let bitrate = |field: &Value| number::<u64>(field).filter(|n| *n > 0);
    Ok(MediaInfo {
        duration: video_duration,
        video_bitrate: bitrate(&video["bit_rate"])
            .or_else(|| bitrate(&value["format"]["bit_rate"])),
        audio_bitrate: stream("audio").and_then(|audio| bitrate(&audio["bit_rate"])),
    })
}

fn number<T: std::str::FromStr>(value: &Value) -> Option<T> {
    if let Some(text) = value.as_str() {
        text.parse().ok()
    } else if value.is_number() {
        value.to_string().parse().ok()
    } else {
        None
    }
}

fn tagged_duration(value: &Value) -> Option<f64> {
    let mut parts = value.as_str()?.split(':');
    let hours = parts.next()?.parse::<u32>().ok()?;
    let minutes = parts.next()?.parse::<u32>().ok()?;
    let seconds = parts.next()?.parse::<f64>().ok()?;
    let duration = f64::from(hours) * 3600.0 + f64::from(minutes) * 60.0 + seconds;
    (parts.next().is_none() && duration.is_finite() && duration > 0.0).then_some(duration)
}

#[derive(Clone, Copy)]
enum Backend {
    Software,
    Nvenc,
    Qsv,
    Amf,
    VideoToolbox,
    Vaapi,
}

#[derive(Clone)]
pub(crate) struct Encoder {
    pub name: String,
    backend: Backend,
    device: Option<&'static str>,
}

impl Encoder {
    pub fn hardware(&self) -> bool {
        !matches!(self.backend, Backend::Software)
    }

    fn options(&self, rate: Rate, args: &mut Vec<OsString>) {
        args.extend(["-c:v".into(), (&self.name).into()]);
        if matches!(self.backend, Backend::Vaapi) {
            args.extend(["-vf".into(), "format=nv12,hwupload".into()]);
        } else {
            args.extend(["-pix_fmt".into(), "yuv420p".into()]);
        }
        match rate {
            Rate::Bitrate(value) => args.extend(["-b:v".into(), value.to_string().into()]),
            Rate::Crf(value) => {
                let quality = 100 - u32::from(value) * 99 / 51;
                let value = value.to_string();
                match self.backend {
                    Backend::Nvenc => args.extend([
                        "-rc".into(),
                        "vbr".into(),
                        "-b:v".into(),
                        "0".into(),
                        "-cq".into(),
                        value.into(),
                    ]),
                    Backend::Qsv => args.extend(["-global_quality".into(), value.into()]),
                    Backend::Amf => {
                        args.extend([
                            "-rc".into(),
                            "cqp".into(),
                            "-qp_i".into(),
                            (&value).into(),
                            "-qp_p".into(),
                            value.into(),
                        ]);
                    }
                    Backend::VideoToolbox => {
                        args.extend(["-q:v".into(), quality.to_string().into()])
                    }
                    Backend::Vaapi => args.extend(["-qp".into(), value.into()]),
                    Backend::Software => {
                        if self.name == "libaom-av1" {
                            args.extend(["-b:v".into(), "0".into()]);
                        }
                        args.extend(["-crf".into(), value.into()]);
                    }
                }
            }
        }
    }

    fn device_options(&self, args: &mut Vec<OsString>) {
        if let Some(device) = self.device {
            args.extend(["-vaapi_device".into(), device.into()]);
        }
    }
}

pub(crate) struct Encoders {
    pub preferred: Encoder,
    pub software: Option<Encoder>,
}

pub(crate) fn choose(
    tools: &Tools,
    codec: Codec,
    rate: Rate,
    cpu: bool,
    cancel: &AtomicBool,
) -> Result<Encoders> {
    let args = ["-hide_banner".into(), "-encoders".into()];
    let bytes = process::capture(&tools.ffmpeg, &args, cancel, Duration::from_secs(10))?;
    let listing = String::from_utf8_lossy(&bytes);
    let available = |name: &str| {
        listing.lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields
                .next()
                .is_some_and(|flags| flags.len() == 6 && flags.starts_with('V'))
                && fields.next() == Some(name)
        })
    };
    let software_names: &[&str] = match codec {
        Codec::H264 => &["libx264"],
        Codec::Hevc => &["libx265"],
        Codec::Av1 => &["libaom-av1", "libsvtav1"],
    };
    let software = software_names
        .iter()
        .copied()
        .find(|name| available(name))
        .map(|name| Encoder {
            name: name.into(),
            backend: Backend::Software,
            device: None,
        });
    let prefix = match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Av1 => "av1",
    };
    let candidates: &[(&str, Backend, Option<&str>)] = if cfg!(target_os = "macos") {
        &[("videotoolbox", Backend::VideoToolbox, None)]
    } else if cfg!(target_os = "linux") {
        &[
            ("nvenc", Backend::Nvenc, None),
            ("qsv", Backend::Qsv, None),
            ("amf", Backend::Amf, None),
            ("vaapi", Backend::Vaapi, Some("/dev/dri/renderD128")),
        ]
    } else {
        &[
            ("nvenc", Backend::Nvenc, None),
            ("qsv", Backend::Qsv, None),
            ("amf", Backend::Amf, None),
        ]
    };
    if !cpu {
        for &(suffix, backend, device) in candidates {
            let name = format!("{prefix}_{suffix}");
            if !available(&name) {
                continue;
            }
            let encoder = Encoder {
                name,
                backend,
                device,
            };
            let mut args = base();
            encoder.device_options(&mut args);
            args.extend([
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                "color=size=256x256:rate=24".into(),
            ]);
            encoder.options(rate, &mut args);
            args.extend([
                "-frames:v".into(),
                "1".into(),
                "-f".into(),
                "null".into(),
                "-".into(),
            ]);
            match process::capture(&tools.ffmpeg, &args, cancel, Duration::from_secs(8)) {
                Ok(_) => {
                    return Ok(Encoders {
                        preferred: encoder,
                        software,
                    });
                }
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(_) => {}
            }
        }
    }
    let preferred = software
        .clone()
        .ok_or_else(|| Error::Message(format!("找不到可用的 {prefix} 编码器")))?;
    Ok(Encoders {
        preferred,
        software,
    })
}

pub(crate) enum Audio {
    Aac(u64),
    Copy,
}

pub(crate) struct Encode<'a> {
    pub input: &'a Path,
    pub output: &'a Path,
    pub rate: Rate,
    pub audio: Audio,
    pub segment: Option<&'a Segment>,
}

fn base() -> Vec<OsString> {
    ["-hide_banner", "-nostdin", "-loglevel", "error"]
        .into_iter()
        .map(Into::into)
        .collect()
}

pub(crate) fn encode(
    tools: &Tools,
    encoder: &Encoder,
    request: Encode<'_>,
    cancel: &AtomicBool,
    progress: Option<&mut dyn FnMut(f64)>,
) -> Result<()> {
    let mut args = base();
    encoder.device_options(&mut args);
    if let Some(segment) = request.segment {
        args.extend(["-ss".into(), segment.start.to_string().into()]);
    }
    args.extend(["-i".into(), request.input.as_os_str().into()]);
    if let Some(segment) = request.segment {
        args.extend(["-t".into(), segment.duration.to_string().into()]);
    }
    encoder.options(request.rate, &mut args);
    match request.audio {
        Audio::Aac(bitrate) => args.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            bitrate.to_string().into(),
        ]),
        Audio::Copy => args.extend(["-c:a".into(), "copy".into()]),
    }
    if progress.is_some() {
        args.extend([
            "-progress".into(),
            "pipe:1".into(),
            "-stats_period".into(),
            "0.5".into(),
        ]);
    }
    args.extend(["-y".into(), request.output.as_os_str().into()]);
    let timeout = request.segment.map(|_| Duration::from_secs(120));
    process::run(&tools.ffmpeg, &args, cancel, timeout, progress)?;
    if request.output.metadata()?.len() == 0 {
        return Err(Error::Process("FFmpeg 未生成有效输出".into()));
    }
    Ok(())
}
