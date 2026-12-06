mod crf;
mod log;
mod media;
mod process;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use media::{Audio, Encode, Encoder};
use process::Tools;
use tempfile::NamedTempFile;

pub use log::{SEPARATOR, event_log};
pub use process::{
    EnvironmentStatus, FFMPEG_DOWNLOAD_URL, ToolSource, ToolStatus, check_environment,
};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Cancelled,
    Timeout,
    Process(String),
    Message(String),
    Io(io::Error),
    Validation(Vec<ValidationIssue>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("已取消"),
            Self::Timeout => f.write_str("FFmpeg 工具运行超时"),
            Self::Message(message) | Self::Process(message) => f.write_str(message),
            Self::Io(error) => error.fmt(f),
            Self::Validation(_) => f.write_str("无效的转码设置"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

#[derive(Clone, Copy, Debug)]
pub enum Rate {
    Bitrate(u64),
    Crf(u8),
}

#[derive(Clone, Debug)]
pub struct Options {
    pub input_dir: PathBuf,
    pub output_dir: Option<PathBuf>,
    pub recursive: bool,
    pub cpu: bool,
    pub codec: Codec,
    pub rate: Rate,
    pub copy_skipped: bool,
    pub min_benefit: f64,
    pub max_samples: usize,
    pub rounds: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    InputDir,
    OutputDir,
    Bitrate,
    Crf,
    MinBenefit,
    MaxSamples,
    Rounds,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationCode {
    Required,
    Positive,
    OutOfRange,
    NotFinite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidationIssue {
    pub field: Field,
    pub code: ValidationCode,
}

impl Options {
    pub fn validate(&self) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();
        let mut check = |invalid, field, code| {
            if invalid {
                issues.push(ValidationIssue { field, code });
            }
        };
        check(
            self.input_dir.as_os_str().is_empty(),
            Field::InputDir,
            ValidationCode::Required,
        );
        check(
            self.output_dir
                .as_ref()
                .is_some_and(|p| p.as_os_str().is_empty()),
            Field::OutputDir,
            ValidationCode::Required,
        );
        check(
            matches!(self.rate, Rate::Bitrate(0)),
            Field::Bitrate,
            ValidationCode::Positive,
        );
        check(
            matches!(self.rate, Rate::Crf(value) if value > 51),
            Field::Crf,
            ValidationCode::OutOfRange,
        );
        check(
            !self.min_benefit.is_finite(),
            Field::MinBenefit,
            ValidationCode::NotFinite,
        );
        check(
            self.max_samples == 0,
            Field::MaxSamples,
            ValidationCode::Positive,
        );
        check(self.rounds == 0, Field::Rounds, ValidationCode::Positive);
        issues
    }

    pub fn effective_rounds(&self) -> usize {
        match self.rate {
            Rate::Bitrate(_) => 1,
            Rate::Crf(_) => self.rounds,
        }
    }
}

#[derive(Debug)]
pub struct PreviewFile {
    pub source: PathBuf,
    pub relative_path: PathBuf,
    pub bytes: u64,
    pub encode_output: PathBuf,
    pub copy_output: PathBuf,
    pub encode_exists: bool,
    pub copy_exists: bool,
}

#[derive(Debug)]
pub struct EncoderStatus {
    pub name: String,
    pub hardware: bool,
    pub software_fallback: Option<String>,
}

pub fn probe_encoder(
    codec: Codec,
    rate: Rate,
    cpu: bool,
    cancel: &AtomicBool,
) -> Result<EncoderStatus> {
    if matches!(rate, Rate::Bitrate(0) | Rate::Crf(52..)) {
        return Err(Error::Message("无效的码率或 CRF 设置".into()));
    }
    let tools = Tools::find(cancel)?;
    let encoders = media::choose(&tools, codec, rate, cpu, cancel)?;
    let hardware = encoders.preferred.hardware();
    Ok(EncoderStatus {
        name: encoders.preferred.name,
        hardware,
        software_fallback: encoders
            .software
            .filter(|_| hardware)
            .map(|encoder| encoder.name),
    })
}

#[derive(Clone, Copy, Debug)]
pub struct MediaInfo {
    pub duration: Option<f64>,
    pub video_bitrate: Option<u64>,
    pub audio_bitrate: Option<u64>,
}

pub fn probe_file(path: &Path, cancel: &AtomicBool) -> Result<MediaInfo> {
    let environment = check_environment(cancel)?;
    let ffprobe = environment
        .ffprobe
        .as_ref()
        .ok_or_else(|| Error::Message(environment.missing_message()))?;
    media::metadata(&ffprobe.path, path, cancel)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Encoded,
    Copied,
    Skipped,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishReason {
    OutputExists,
    OutputPublishedConcurrently,
    LowBitrate,
    LowEstimatedBenefit,
    NoActualBenefit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Cancelled,
    Timeout,
    Process,
    Invalid,
    Io,
}

#[derive(Debug)]
pub struct ErrorInfo {
    pub kind: ErrorKind,
    pub message: String,
}

impl From<&Error> for ErrorInfo {
    fn from(error: &Error) -> Self {
        let kind = match error {
            Error::Cancelled => ErrorKind::Cancelled,
            Error::Timeout => ErrorKind::Timeout,
            Error::Process(_) => ErrorKind::Process,
            Error::Message(_) | Error::Validation(_) => ErrorKind::Invalid,
            Error::Io(_) => ErrorKind::Io,
        };
        Self {
            kind,
            message: error.to_string(),
        }
    }
}

#[derive(Debug)]
pub enum Event {
    Ready {
        ffmpeg: PathBuf,
    },
    DetectingHardware,
    BatchReady {
        total: usize,
        encoder: String,
        hardware: bool,
    },
    Started {
        path: PathBuf,
        index: usize,
        total: usize,
    },
    Encoder {
        name: String,
        hardware: bool,
    },
    FileProbed(MediaInfo),
    AttemptRestarted {
        index: usize,
        attempt: usize,
        encoder: String,
        error: ErrorInfo,
    },
    Bitrates {
        original: Option<u64>,
        target: u64,
    },
    Round {
        round: usize,
        total: usize,
    },
    Sampling {
        count: usize,
    },
    Sample {
        index: usize,
        count: usize,
        start: f64,
        end: f64,
        ratio: std::result::Result<f64, ErrorInfo>,
    },
    Estimate {
        benefit: f64,
        skipped: bool,
        high_variance: bool,
        promising: Option<(usize, f64)>,
    },
    Encoding {
        round: usize,
        duration: Option<f64>,
        audio_bitrate: Option<u64>,
    },
    Progress {
        round: usize,
        seconds: f64,
        duration: Option<f64>,
        elapsed: std::time::Duration,
    },
    RoundDone {
        round: usize,
        duration: Option<f64>,
        before: u64,
        after: u64,
        accepted: bool,
    },
    RoundStopped {
        round: usize,
        reason: FinishReason,
    },
    CrfDone {
        rounds: usize,
        before: u64,
        after: u64,
    },
    Finished {
        index: usize,
        outcome: Outcome,
        output: Option<PathBuf>,
        reason: Option<FinishReason>,
        error: Option<ErrorInfo>,
    },
    Warning(String),
}

#[derive(Default, Debug)]
pub struct Summary {
    pub encoded: usize,
    pub copied: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: bool,
}

pub fn parse_bitrate(value: &str) -> std::result::Result<u64, String> {
    let normalized = value.trim().to_ascii_uppercase();
    let bitrate = if let Some(number) = normalized.strip_suffix('M') {
        scaled_bitrate(number, 1_000_000.0)
    } else if let Some(number) = normalized.strip_suffix('K') {
        scaled_bitrate(number, 1_000.0)
    } else {
        normalized.parse().ok()
    };
    bitrate
        .filter(|rate| *rate > 0)
        .ok_or_else(|| format!("无效码率：{value}。请输入如 1000K、2M 或正整数 bps"))
}

fn scaled_bitrate(number: &str, scale: f64) -> Option<u64> {
    let value = number.parse::<f64>().ok()? * scale;
    (value.is_finite() && value >= 1.0 && value < u64::MAX as f64).then_some(value as u64)
}

pub fn run(options: &Options, cancel: &AtomicBool, mut emit: impl FnMut(Event)) -> Result<Summary> {
    let issues = options.validate();
    if !issues.is_empty() {
        return Err(Error::Validation(issues));
    }
    let (_, jobs) = planned_jobs(options, cancel)?;
    if let Some(output) = &options.output_dir {
        fs::create_dir_all(output)?;
    }
    let mut summary = Summary::default();
    if jobs.is_empty() {
        emit(Event::BatchReady {
            total: 0,
            encoder: String::new(),
            hardware: false,
        });
        return Ok(summary);
    }
    let tools = Tools::find(cancel)?;
    emit(Event::Ready {
        ffmpeg: tools.ffmpeg.clone(),
    });
    if !options.cpu {
        emit(Event::DetectingHardware);
    }
    let encoders = media::choose(&tools, options.codec, options.rate, options.cpu, cancel)?;
    emit(Event::BatchReady {
        total: jobs.len(),
        encoder: encoders.preferred.name.clone(),
        hardware: encoders.preferred.hardware(),
    });
    let mut batch = Batch {
        options,
        tools,
        cancel,
        emit: &mut emit,
    };
    let total = jobs.len();
    for (index, job) in jobs.iter().enumerate() {
        if cancelled(cancel).is_err() {
            summary.cancelled = true;
            break;
        }
        (batch.emit)(Event::Started {
            path: job.source.clone(),
            index: index + 1,
            total,
        });
        let mut result = batch.convert(job, &encoders.preferred);
        if matches!(result, Err(Error::Process(_) | Error::Timeout))
            && encoders.preferred.hardware()
            && let Some(software) = &encoders.software
        {
            (batch.emit)(Event::AttemptRestarted {
                index: index + 1,
                attempt: 2,
                encoder: software.name.clone(),
                error: (&result.unwrap_err()).into(),
            });
            result = batch.convert(job, software);
        }
        let (outcome, output, reason, error) = match result {
            Ok((outcome, output, reason)) => (outcome, output.map(Path::to_owned), reason, None),
            Err(Error::Cancelled) => (Outcome::Cancelled, None, None, None),
            Err(error) => (Outcome::Failed, None, None, Some((&error).into())),
        };
        match outcome {
            Outcome::Encoded => summary.encoded += 1,
            Outcome::Copied => summary.copied += 1,
            Outcome::Skipped => summary.skipped += 1,
            Outcome::Failed => summary.failed += 1,
            Outcome::Cancelled => summary.cancelled = true,
        }
        (batch.emit)(Event::Finished {
            index: index + 1,
            outcome,
            output,
            reason,
            error,
        });
        if summary.cancelled {
            break;
        }
    }
    Ok(summary)
}

pub fn preview(options: &Options, cancel: &AtomicBool) -> Result<Vec<PreviewFile>> {
    let issues: Vec<_> = options
        .validate()
        .into_iter()
        .filter(|issue| matches!(issue.field, Field::InputDir | Field::OutputDir))
        .collect();
    if !issues.is_empty() {
        return Err(Error::Validation(issues));
    }
    let (input, jobs) = planned_jobs(options, cancel)?;
    jobs.into_iter()
        .map(|job| {
            cancelled(cancel)?;
            Ok(PreviewFile {
                bytes: job.source.metadata()?.len(),
                relative_path: job
                    .source
                    .strip_prefix(&input)
                    .expect("scanned below input")
                    .to_owned(),
                source: job.source,
                encode_exists: job.encode_output.exists(),
                copy_exists: job.copy_output.exists(),
                encode_output: job.encode_output,
                copy_output: job.copy_output,
            })
        })
        .collect()
}

fn planned_jobs(options: &Options, cancel: &AtomicBool) -> Result<(PathBuf, Vec<Job>)> {
    cancelled(cancel)?;
    let input = options.input_dir.canonicalize()?;
    if !input.is_dir() {
        return Err(Error::Message(format!(
            "输入路径不是目录：{}",
            input.display()
        )));
    }
    let output = options
        .output_dir
        .as_deref()
        .map(resolve_output)
        .transpose()?;
    let output = output.as_deref().filter(|path| *path != input);
    let files = scan(&input, output, options.recursive, cancel)?;
    let jobs = plan_jobs(files, &input, output);
    Ok((input, jobs))
}

fn resolve_output(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            part => {
                resolved.push(part);
                if matches!(part, std::path::Component::Normal(_)) {
                    match resolved.canonicalize() {
                        Ok(path) if path.is_dir() => resolved = path,
                        Ok(path) => {
                            return Err(Error::Message(format!(
                                "输出路径不是目录：{}",
                                path.display()
                            )));
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
    }
    Ok(resolved)
}

fn cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

fn scan(
    root: &Path,
    excluded: Option<&Path>,
    recursive: bool,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        cancelled(cancel)?;
        for entry in fs::read_dir(directory)? {
            cancelled(cancel)?;
            let entry = entry?;
            let path = entry.path();
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(".reencoder-")
            {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_dir() && recursive && Some(path.as_path()) != excluded {
                directories.push(path);
            } else if (file_type.is_file() || (file_type.is_symlink() && path.is_file()))
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        ["mp4", "mkv", "avi", "mov", "flv", "webm", "wmv", "m4v"]
                            .iter()
                            .any(|known| ext.eq_ignore_ascii_case(known))
                    })
                && !(excluded.is_none()
                    && path
                        .file_stem()
                        .is_some_and(|stem| stem.to_string_lossy().ends_with("_compressed")))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

struct Job {
    source: PathBuf,
    encode_output: PathBuf,
    copy_output: PathBuf,
}

fn plan_jobs(files: Vec<PathBuf>, input: &Path, output: Option<&Path>) -> Vec<Job> {
    let mut jobs = files
        .into_iter()
        .map(|source| {
            let copy_output = if let Some(root) = output {
                root.join(
                    source
                        .strip_prefix(input)
                        .expect("scanned beneath input root"),
                )
            } else {
                let mut name = source.file_stem().expect("video stem").to_owned();
                name.push("_compressed.");
                name.push(source.extension().expect("video extension"));
                source.with_file_name(name)
            };
            let encode_output = copy_output.with_extension("mp4");
            Job {
                source,
                encode_output,
                copy_output,
            }
        })
        .collect::<Vec<_>>();
    let key = |path: &Path| {
        if cfg!(windows) || cfg!(target_os = "macos") {
            PathBuf::from(path.to_string_lossy().to_lowercase())
        } else {
            path.to_owned()
        }
    };
    let copies: HashMap<_, _> = jobs
        .iter()
        .enumerate()
        .map(|(i, job)| (key(&job.copy_output), i))
        .collect();
    let mut reserved: HashSet<_> = copies.keys().cloned().collect();
    let mut alternates = Vec::new();
    for (i, job) in jobs.iter().enumerate() {
        let target = key(&job.encode_output);
        if copies.get(&target) != Some(&i) && !reserved.insert(target) {
            alternates.push(i);
        }
    }
    for i in alternates {
        let job = &mut jobs[i];
        let suffix = "_compressed";
        let stem = if output.is_none() {
            job.source.file_stem().expect("source stem")
        } else {
            job.copy_output.file_stem().expect("output stem")
        };
        let extension = job.copy_output.extension().expect("output extension");
        let mut number = 0;
        loop {
            let mut name = stem.to_owned();
            name.push(".");
            name.push(extension);
            if number != 0 {
                name.push(format!(".{number}"));
            }
            if output.is_none() {
                name.push(suffix);
            }
            name.push(".mp4");
            let candidate = job.copy_output.with_file_name(name);
            if reserved.insert(key(&candidate)) {
                job.encode_output = candidate;
                break;
            }
            number += 1;
        }
    }
    jobs
}

struct Batch<'a> {
    options: &'a Options,
    tools: Tools,
    cancel: &'a AtomicBool,
    emit: &'a mut dyn FnMut(Event),
}

type FileResult<'a> = Result<(Outcome, Option<&'a Path>, Option<FinishReason>)>;

impl Batch<'_> {
    fn convert<'a>(&mut self, job: &'a Job, encoder: &Encoder) -> FileResult<'a> {
        for path in [&job.encode_output, &job.copy_output] {
            if path.exists() {
                return Ok((
                    Outcome::Skipped,
                    Some(path),
                    Some(FinishReason::OutputExists),
                ));
            }
        }
        let metadata = match media::metadata(&self.tools.ffprobe, &job.source, self.cancel) {
            Err(Error::Process(message)) => return Err(Error::Message(message)),
            Err(Error::Timeout) => return Err(Error::Message("FFprobe 探测超时".into())),
            result => result?,
        };
        (self.emit)(Event::FileProbed(metadata));
        (self.emit)(Event::Encoder {
            name: encoder.name.clone(),
            hardware: encoder.hardware(),
        });
        if let Rate::Bitrate(target) = self.options.rate {
            (self.emit)(Event::Bitrates {
                original: metadata.video_bitrate,
                target,
            });
            if metadata.video_bitrate.is_some_and(|rate| rate <= target) {
                return self.skip(job, FinishReason::LowBitrate);
            }
        }
        let directory = job.encode_output.parent().expect("output directory");
        fs::create_dir_all(directory)?;
        match self.options.rate {
            Rate::Bitrate(_) => {
                (self.emit)(Event::Round { round: 1, total: 1 });
                let temp = temporary(directory, ".mp4")?;
                let original_size = job.source.metadata()?.len();
                self.full_encode(
                    encoder,
                    &job.source,
                    temp.path(),
                    &metadata,
                    Audio::Aac(metadata.audio_bitrate.unwrap_or(128_000)),
                    (1, original_size),
                )?;
                publish(
                    temp,
                    &job.encode_output,
                    Outcome::Encoded,
                    None,
                    self.cancel,
                )
            }
            Rate::Crf(_) => self.convert_crf(job, encoder, metadata, directory),
        }
    }

    fn skip<'a>(&self, job: &'a Job, reason: FinishReason) -> FileResult<'a> {
        if self.options.copy_skipped {
            self.copy(job, reason)
        } else {
            Ok((Outcome::Skipped, None, Some(reason)))
        }
    }

    fn copy<'a>(&self, job: &'a Job, reason: FinishReason) -> FileResult<'a> {
        cancelled(self.cancel)?;
        let directory = job.copy_output.parent().expect("copy directory");
        fs::create_dir_all(directory)?;
        let temp = temporary(directory, ".tmp")?;
        let mut source = fs::File::open(&job.source)?;
        let mut output = temp.reopen()?;
        let mut buffer = vec![0; 256 * 1024];
        use io::{Read, Write};
        loop {
            cancelled(self.cancel)?;
            let count = source.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            output.write_all(&buffer[..count])?;
        }
        let metadata = source.metadata()?;
        let mut times = fs::FileTimes::new();
        if let Ok(modified) = metadata.modified() {
            times = times.set_modified(modified);
        }
        if let Ok(accessed) = metadata.accessed() {
            times = times.set_accessed(accessed);
        }
        output.set_times(times)?;
        drop(output);
        publish(
            temp,
            &job.copy_output,
            Outcome::Copied,
            Some(reason),
            self.cancel,
        )
    }

    fn convert_crf<'a>(
        &mut self,
        job: &'a Job,
        encoder: &Encoder,
        mut metadata: MediaInfo,
        directory: &Path,
    ) -> FileResult<'a> {
        let mut best: Option<NamedTempFile> = None;
        let mut initial_size = 0;
        let mut accepted = 0;
        for round in 1..=self.options.rounds {
            cancelled(self.cancel)?;
            let source = best
                .as_ref()
                .map_or(job.source.as_path(), |temp| temp.path());
            if round > 1 {
                metadata = media::metadata(&self.tools.ffprobe, source, self.cancel)?;
            }
            let size = source.metadata()?.len();
            if round == 1 {
                initial_size = size;
            }
            (self.emit)(Event::Round {
                round,
                total: self.options.rounds,
            });
            if self.sample(encoder, source, size, &metadata, directory)? {
                let reason = FinishReason::LowEstimatedBenefit;
                (self.emit)(Event::RoundStopped { round, reason });
                if round == 1 {
                    return self.skip(job, reason);
                }
                break;
            }
            let temp = temporary(directory, ".mp4")?;
            let audio = if round == 1 {
                Audio::Aac(metadata.audio_bitrate.unwrap_or(128_000))
            } else {
                Audio::Copy
            };
            let compressed = self.full_encode(
                encoder,
                source,
                temp.path(),
                &metadata,
                audio,
                (round, size),
            )?;
            if compressed >= size {
                let reason = FinishReason::NoActualBenefit;
                (self.emit)(Event::RoundStopped { round, reason });
                if round == 1 {
                    return self.copy(job, reason);
                }
                break;
            }
            best = Some(temp);
            accepted += 1;
        }
        let best = best.expect("CRF produced a result or returned early");
        let after = best.path().metadata()?.len();
        let result = publish(
            best,
            &job.encode_output,
            Outcome::Encoded,
            None,
            self.cancel,
        )?;
        if result.0 == Outcome::Encoded {
            (self.emit)(Event::CrfDone {
                rounds: accepted,
                before: initial_size,
                after,
            });
        }
        Ok(result)
    }

    fn sample(
        &mut self,
        encoder: &Encoder,
        source: &Path,
        size: u64,
        metadata: &MediaInfo,
        directory: &Path,
    ) -> Result<bool> {
        let Some(duration) = metadata.duration else {
            (self.emit)(Event::Sampling { count: 0 });
            return Ok(false);
        };
        let segments = crf::segments(duration, self.options.max_samples);
        (self.emit)(Event::Sampling {
            count: segments.len(),
        });
        let mut sizes = Vec::with_capacity(segments.len());
        for (index, segment) in segments.iter().enumerate() {
            let temp = temporary(directory, ".mp4")?;
            let request = Encode {
                input: source,
                output: temp.path(),
                rate: self.options.rate,
                audio: Audio::Aac(128_000),
                segment: Some(segment),
            };
            let encoded = media::encode(&self.tools, encoder, request, self.cancel, None);
            let abort = encoder.hardware() && encoded.is_err();
            let result = match encoded {
                Ok(()) => {
                    let original = (size as f64 * (segment.duration / duration)) as u64;
                    let compressed = temp.path().metadata()?.len();
                    if original == 0 {
                        Err(Error::Message("无法估算采样片段的原始大小".into()))
                    } else {
                        sizes.push((original, compressed));
                        Ok(compressed as f64 / original as f64)
                    }
                }
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) => Err(error),
            };
            (self.emit)(Event::Sample {
                index: index + 1,
                count: segments.len(),
                start: segment.start,
                end: segment.start + segment.duration,
                ratio: result.as_ref().copied().map_err(ErrorInfo::from),
            });
            if abort {
                result?;
            }
        }
        if let Some(estimate) = crf::estimate(&sizes, self.options.min_benefit) {
            (self.emit)(Event::Estimate {
                benefit: estimate.benefit,
                skipped: estimate.skipped,
                high_variance: estimate.high_variance,
                promising: estimate.promising,
            });
            Ok(estimate.skipped)
        } else {
            if !segments.is_empty() {
                (self.emit)(Event::Warning("无法取得有效采样，直接进行转码".into()));
            }
            Ok(false)
        }
    }

    fn full_encode(
        &mut self,
        encoder: &Encoder,
        input: &Path,
        output: &Path,
        metadata: &MediaInfo,
        audio: Audio,
        (round, before): (usize, u64),
    ) -> Result<u64> {
        (self.emit)(Event::Encoding {
            round,
            duration: metadata.duration,
            audio_bitrate: match audio {
                Audio::Aac(bitrate) => Some(bitrate),
                Audio::Copy => None,
            },
        });
        let request = Encode {
            input,
            output,
            rate: self.options.rate,
            audio,
            segment: None,
        };
        let started = std::time::Instant::now();
        let mut progress = |seconds| {
            (self.emit)(Event::Progress {
                round,
                seconds,
                duration: metadata.duration,
                elapsed: started.elapsed(),
            })
        };
        media::encode(
            &self.tools,
            encoder,
            request,
            self.cancel,
            Some(&mut progress),
        )?;
        let after = output.metadata()?.len();
        (self.emit)(Event::RoundDone {
            round,
            duration: metadata.duration,
            before,
            after,
            accepted: matches!(self.options.rate, Rate::Bitrate(_)) || after < before,
        });
        Ok(after)
    }
}

fn temporary(directory: &Path, extension: &str) -> Result<NamedTempFile> {
    Ok(tempfile::Builder::new()
        .prefix(".reencoder-")
        .suffix(extension)
        .tempfile_in(directory)?)
}

fn publish<'a>(
    temp: NamedTempFile,
    output: &'a Path,
    outcome: Outcome,
    reason: Option<FinishReason>,
    cancel: &AtomicBool,
) -> FileResult<'a> {
    cancelled(cancel)?;
    match temp.persist_noclobber(output) {
        Ok(_) => Ok((outcome, Some(output), reason)),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok((
            Outcome::Skipped,
            Some(output),
            Some(FinishReason::OutputPublishedConcurrently),
        )),
        Err(error) => Err(error.error.into()),
    }
}
