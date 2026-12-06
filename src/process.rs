use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::{Error, Result};

const STDERR_LIMIT: usize = 8192;
const CAPTURE_LIMIT: usize = 1024 * 1024;

pub const FFMPEG_DOWNLOAD_URL: &str = "https://ffmpeg.org/download.html";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolSource {
    Path,
    ToolDirectory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolStatus {
    pub path: PathBuf,
    pub version: String,
    pub source: ToolSource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentStatus {
    pub ffmpeg: Option<ToolStatus>,
    pub ffprobe: Option<ToolStatus>,
    pub tool_dir: PathBuf,
}

impl EnvironmentStatus {
    pub fn missing_message(&self) -> String {
        let missing: Vec<String> = [
            ("ffmpeg", self.ffmpeg.is_none()),
            ("ffprobe", self.ffprobe.is_none()),
        ]
        .into_iter()
        .filter(|&(_, is_missing)| is_missing)
        .map(|(name, _)| tool_filename(name))
        .collect();
        if missing.is_empty() {
            return String::new();
        }
        let names = missing.join("、");
        format!(
            "找不到可用的 {names}。\n\
             请从 FFmpeg 官方下载页获取：{FFMPEG_DOWNLOAD_URL}\n\
             1. 将其安装并添加到系统 PATH；或\n\
             2. 将 {names} 直接复制到目录：{}\n\
             如果下载的是压缩包且内部包含 bin 目录，请将 bin 目录中的可执行文件直接复制到上述目录（不要保留多层子目录）。\n\
             在 Linux / macOS 上如无法执行，请先赋予可执行权限（例如执行 chmod +x）。",
            self.tool_dir.display()
        )
    }
}

pub fn check_environment(cancel: &AtomicBool) -> Result<EnvironmentStatus> {
    check_cancelled(cancel)?;
    let tool_dir = tool_directory()?;
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let path_dirs: Vec<PathBuf> = std::env::split_paths(&path_env)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    let ffmpeg = find_tool("ffmpeg", &path_dirs, &tool_dir, cancel)?;
    let ffprobe = find_tool("ffprobe", &path_dirs, &tool_dir, cancel)?;
    Ok(EnvironmentStatus {
        ffmpeg,
        ffprobe,
        tool_dir,
    })
}

pub(crate) struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl Tools {
    pub fn find(cancel: &AtomicBool) -> Result<Self> {
        let status = check_environment(cancel)?;
        match (&status.ffmpeg, &status.ffprobe) {
            (Some(ffmpeg), Some(ffprobe)) => Ok(Self {
                ffmpeg: ffmpeg.path.clone(),
                ffprobe: ffprobe.path.clone(),
            }),
            _ => Err(Error::Message(status.missing_message())),
        }
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

fn tool_directory() -> Result<PathBuf> {
    let location = std::env::current_exe()?;
    Ok(std::path::absolute(location.with_file_name("ffmpeg_bin"))?)
}

fn tool_filename(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn find_tool(
    name: &str,
    path_dirs: &[PathBuf],
    tool_dir: &Path,
    cancel: &AtomicBool,
) -> Result<Option<ToolStatus>> {
    let filename = tool_filename(name);
    let candidates = path_dirs
        .iter()
        .map(|dir| (dir.join(&filename), ToolSource::Path))
        .chain(std::iter::once((
            tool_dir.join(&filename),
            ToolSource::ToolDirectory,
        )));
    for (candidate, source) in candidates {
        check_cancelled(cancel)?;
        if !candidate.is_file() {
            continue;
        }
        let candidate = std::path::absolute(candidate)?;
        if let Some(version) = probe_tool(&candidate, name, cancel)? {
            return Ok(Some(ToolStatus {
                path: candidate,
                version,
                source,
            }));
        }
    }
    Ok(None)
}

fn probe_tool(path: &Path, name: &str, cancel: &AtomicBool) -> Result<Option<String>> {
    match capture(path, &["-version".into()], cancel, Duration::from_secs(5)) {
        Ok(output) => Ok(parse_version(&output, name)),
        Err(Error::Cancelled) => Err(Error::Cancelled),
        Err(_) => Ok(None),
    }
}

fn parse_version(output: &[u8], name: &str) -> Option<String> {
    let text = String::from_utf8_lossy(output);
    let line = text.lines().next()?.trim_end();
    let prefix = format!("{name} version ");
    let rest = line.strip_prefix(&prefix)?.trim();
    (!rest.is_empty()).then(|| line.to_owned())
}

pub(crate) fn capture(
    program: &Path,
    args: &[OsString],
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<Vec<u8>> {
    run(program, args, cancel, Some(timeout), None)
}

pub(crate) fn run(
    program: &Path,
    args: &[OsString],
    cancel: &AtomicBool,
    timeout: Option<Duration>,
    mut progress: Option<&mut dyn FnMut(f64)>,
) -> Result<Vec<u8>> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("stdout configured as pipe");
    let stderr = child.stderr.take().expect("stderr configured as pipe");
    let reports_progress = progress.is_some();
    let (sender, receiver) = mpsc::sync_channel(16);
    let out_reader = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut reader = BufReader::new(stdout);
        if !reports_progress {
            return bounded_read(reader, CAPTURE_LIMIT, false);
        }
        let mut line = String::new();
        while reader.read_line(&mut line)? != 0 {
            if let Some(time) = line.strip_prefix("out_time_us=")
                && let Ok(micros) = time.trim().parse::<u64>()
                && sender.send(micros as f64 / 1_000_000.0).is_err()
            {
                break;
            }
            line.clear();
        }
        Ok(Vec::new())
    });
    let err_reader = thread::spawn(move || bounded_read(stderr, STDERR_LIMIT, true));

    let started = Instant::now();
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err(Error::Cancelled);
        }
        if timeout.is_some_and(|limit| started.elapsed() >= limit) {
            break Err(Error::Timeout);
        }
        while let Ok(seconds) = receiver.try_recv() {
            if let Some(callback) = &mut progress {
                callback(seconds);
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(error) => break Err(error.into()),
        }
    };

    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    } else if let Some(callback) = &mut progress {
        for seconds in &receiver {
            callback(seconds);
        }
    }
    // Releasing the receiver also unblocks the reader on cancellation.
    drop(receiver);
    let out = out_reader.join().expect("FFmpeg stdout reader");
    let errors = err_reader.join().expect("FFmpeg stderr reader");
    let status = result?;
    let errors = errors?;
    if !status.success() {
        return Err(Error::Process(format!(
            "{} ({status})：{}",
            program
                .file_name()
                .unwrap_or(program.as_os_str())
                .to_string_lossy(),
            String::from_utf8_lossy(&errors).trim()
        )));
    }
    out.map_err(Into::into)
}

fn bounded_read(mut reader: impl Read, limit: usize, tail: bool) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0; 4096];
    let mut truncated = false;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let excess = (output.len() + count).saturating_sub(limit);
        if tail {
            output.drain(..excess);
            output.extend_from_slice(&buffer[..count]);
        } else {
            output.extend_from_slice(&buffer[..count - excess]);
            truncated |= excess > 0;
        }
    }
    if truncated {
        return Err(io::Error::other("FFmpeg 输出超过读取上限"));
    }
    Ok(output)
}
