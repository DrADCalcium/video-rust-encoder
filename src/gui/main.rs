#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod model;
mod settings;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use model::{Batch, DropFeedback, FileState, Kind, Level, LogEntry};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use video_rust_encoder::{self as encoder, Codec, Field, Options, Rate, ValidationCode};

slint::include_modules!();

/// 界面线程独占的控制器状态
struct App {
    window: Weak<AppWindow>,
    files: Vec<FileState>,
    file_model: Rc<VecModel<FileRow>>,
    queue_map: Vec<usize>,
    logs: VecDeque<LogEntry>,
    log_model: Rc<VecModel<LogLine>>,
    batch: Option<Arc<Mutex<Batch>>>,
    cancel: Arc<AtomicBool>,
    quit_when_idle: bool,
    sync_timer: Timer,
    scan_timer: Timer,
    scan_cancel: Arc<AtomicBool>,
    detail_index: Option<usize>,
}

type Shared = Rc<RefCell<App>>;

// 控制器只在界面线程使用；后台线程回调经 invoke_from_event_loop 回到界面线程后从这里取
thread_local! {
    static APP: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

fn current_app() -> Option<Shared> {
    APP.with(|a| a.borrow().clone())
}

/// 用于丢弃过期的后台结果（扫描、编码器检测）
static SCAN_GEN: AtomicU64 = AtomicU64::new(0);
static PROBE_GEN: AtomicU64 = AtomicU64::new(0);

fn main() -> Result<(), slint::PlatformError> {
    let window = AppWindow::new()?;
    window
        .global::<Theme>()
        .set_mac(env!("GUI_STYLE") == "cupertino");
    let app: Shared = Rc::new(RefCell::new(App {
        window: window.as_weak(),
        files: Vec::new(),
        file_model: Rc::new(VecModel::default()),
        queue_map: Vec::new(),
        logs: VecDeque::new(),
        log_model: Rc::new(VecModel::default()),
        batch: None,
        cancel: Arc::new(AtomicBool::new(false)),
        quit_when_idle: false,
        sync_timer: Timer::default(),
        scan_timer: Timer::default(),
        scan_cancel: Arc::new(AtomicBool::new(false)),
        detail_index: None,
    }));

    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    {
        let state = window.global::<AppState>();
        settings::load(&state);
        let a = app.borrow();
        state.set_files(ModelRc::from(a.file_model.clone()));
        state.set_logs(ModelRc::from(a.log_model.clone()));
        state.set_queue_files(ModelRc::new(VecModel::<FileRow>::default()));
        state.set_platform_backends(platform_backends().into());
    }
    apply_appearance(&window);
    connect(&window, &app);
    setup_file_drop(&window, &app);
    validate(&window);
    refresh_environment(&window);
    probe_encoder(&window);
    schedule_scan(&app, Duration::ZERO);

    // 关闭窗口时若仍在处理：先请求取消，后台收尾后再退出
    {
        let app = app.clone();
        window.window().on_close_requested(move || {
            let mut a = app.borrow_mut();
            if let Some(w) = a.window.upgrade() {
                settings::save(&w.global::<AppState>());
            }
            if a.batch.is_some() {
                a.cancel.store(true, Ordering::Relaxed);
                a.quit_when_idle = true;
                if let Some(w) = a.window.upgrade() {
                    w.global::<AppState>().set_cancelling(true);
                    w.global::<AppState>()
                        .set_batch_status("正在停止并清理临时文件，完成后自动退出…".into());
                }
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                a.scan_cancel.store(true, Ordering::Relaxed);
                slint::CloseRequestResponse::HideWindow
            }
        });
    }
    window.run()
}

fn platform_backends() -> &'static str {
    if cfg!(target_os = "macos") {
        "Apple VideoToolbox"
    } else if cfg!(target_os = "linux") {
        "NVIDIA NVENC → Intel QSV → AMD AMF → VAAPI"
    } else {
        "NVIDIA NVENC → Intel QSV → AMD AMF"
    }
}

fn apply_appearance(window: &AppWindow) {
    let scheme = match window.global::<AppState>().get_appearance() {
        1 => slint::language::ColorScheme::Light,
        2 => slint::language::ColorScheme::Dark,
        _ => slint::language::ColorScheme::Unknown,
    };
    window.global::<Palette>().set_color_scheme(scheme);
}

fn codec_of(state: &AppState<'_>) -> Codec {
    match state.get_codec() {
        1 => Codec::Hevc,
        2 => Codec::Av1,
        _ => Codec::H264,
    }
}

/// 从界面读取设置。码率或阈值文本无法解析时返回字段错误。
fn read_options(state: &AppState<'_>) -> (Options, Vec<(Field, String)>) {
    let mut errors = Vec::new();
    let rate = if state.get_crf_mode() {
        Rate::Crf(state.get_crf().clamp(0, 255) as u8)
    } else {
        match encoder::parse_bitrate(&state.get_bitrate()) {
            Ok(v) => Rate::Bitrate(v),
            Err(e) => {
                errors.push((Field::Bitrate, e));
                Rate::Bitrate(1_000_000)
            }
        }
    };
    let min_benefit = match state
        .get_min_benefit()
        .trim()
        .trim_end_matches('%')
        .parse::<f64>()
    {
        Ok(v) if v.is_finite() => v,
        _ => {
            if state.get_crf_mode() {
                errors.push((Field::MinBenefit, "请输入数字，如 -10 或 5".into()));
            }
            -10.0
        }
    };
    let output = state.get_output_dir();
    let options = Options {
        input_dir: PathBuf::from(state.get_input_dir().trim()),
        output_dir: state
            .get_use_output_dir()
            .then(|| PathBuf::from(output.trim())),
        recursive: state.get_recursive(),
        cpu: !state.get_use_gpu(),
        codec: codec_of(state),
        rate,
        copy_skipped: state.get_copy_skipped(),
        min_benefit,
        max_samples: state.get_max_samples().max(0) as usize,
        rounds: state.get_rounds().max(0) as usize,
    };
    for issue in options.validate() {
        let message = match (issue.field, issue.code) {
            (Field::InputDir, _) => "请选择输入目录",
            (Field::OutputDir, _) => "请选择输出目录，或取消“输出到指定目录”",
            (_, ValidationCode::Positive) => "必须为正数",
            (_, ValidationCode::OutOfRange) => "超出允许范围",
            (_, ValidationCode::NotFinite) => "请输入有限数字",
            (_, ValidationCode::Required) => "必填",
        };
        if !errors.iter().any(|(f, _)| *f == issue.field) {
            errors.push((issue.field, message.into()));
        }
    }
    (options, errors)
}

/// 刷新字段错误和等效命令行，返回设置是否可用于开始处理
fn validate(window: &AppWindow) -> bool {
    let state = window.global::<AppState>();
    let (options, errors) = read_options(&state);
    let get = |field| {
        errors
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, m)| SharedString::from(m.as_str()))
            .unwrap_or_default()
    };
    state.set_err_input(if state.get_input_dir().is_empty() {
        SharedString::default()
    } else {
        get(Field::InputDir)
    });
    state.set_err_output(get(Field::OutputDir));
    state.set_err_bitrate(get(Field::Bitrate));
    state.set_err_min_benefit(get(Field::MinBenefit));
    state.set_command_line(model::command_line(&options, &state.get_bitrate()).into());
    errors.is_empty()
}

/// 在后台线程执行 `work`，完成后回到界面线程调用 `done`
fn background<T: Send + 'static>(
    window: &AppWindow,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&AppWindow, T) + Send + 'static,
) {
    let weak = window.as_weak();
    std::thread::spawn(move || {
        let result = work();
        let _ = weak.upgrade_in_event_loop(move |w| done(&w, result));
    });
}

fn refresh_environment(window: &AppWindow) {
    let state = window.global::<AppState>();
    if state.get_env_busy() {
        return;
    }
    state.set_env_busy(true);
    background(
        window,
        || encoder::check_environment(&AtomicBool::new(false)),
        |w, result| {
            let state = w.global::<AppState>();
            state.set_env_busy(false);
            match result {
                Ok(env) => {
                    let describe = |tool: &Option<encoder::ToolStatus>| match tool {
                        Some(t) => (
                            format!(
                                "版本 {} · 来自{}",
                                short_version(&t.version),
                                match t.source {
                                    encoder::ToolSource::Path => "系统 PATH",
                                    encoder::ToolSource::ToolDirectory => "程序目录 ffmpeg_bin",
                                }
                            ),
                            t.path.display().to_string(),
                        ),
                        None => ("未找到".into(), String::new()),
                    };
                    let (ft, fp) = describe(&env.ffmpeg);
                    let (pt, pp) = describe(&env.ffprobe);
                    state.set_ffmpeg_text(ft.into());
                    state.set_ffmpeg_path(fp.into());
                    state.set_ffprobe_text(pt.into());
                    state.set_ffprobe_path(pp.into());
                    state.set_tool_dir(env.tool_dir.display().to_string().into());
                    state.set_missing_help(env.missing_message().into());
                    state.set_ffmpeg_ok(env.ffmpeg.is_some() && env.ffprobe.is_some());
                }
                Err(e) => {
                    state.set_ffmpeg_ok(false);
                    state.set_ffmpeg_text(format!("检测失败：{e}").into());
                }
            }
        },
    );
}

/// "ffmpeg version 8.1-essentials_build-www.gyan.dev Copyright ..." → "8.1-essentials_build-www.gyan.dev"
fn short_version(text: &str) -> &str {
    let mut words = text.split_whitespace();
    while let Some(w) = words.next() {
        if w == "version" {
            return words.next().unwrap_or(text);
        }
    }
    text.split_whitespace().next().unwrap_or(text)
}

fn probe_encoder(window: &AppWindow) {
    let state = window.global::<AppState>();
    let (options, _) = read_options(&state);
    let generation = PROBE_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    state.set_encoder_busy(true);
    background(
        window,
        move || {
            encoder::probe_encoder(
                options.codec,
                options.rate,
                options.cpu,
                &AtomicBool::new(false),
            )
        },
        move |w, result| {
            if PROBE_GEN.load(Ordering::Relaxed) != generation {
                return; // 设置已变化，等待更新的检测结果
            }
            let state = w.global::<AppState>();
            state.set_encoder_busy(false);
            match result {
                Ok(status) => {
                    state.set_encoder_name(
                        model::encoder_label(&status.name, status.hardware).into(),
                    );
                    let note = match (&status.software_fallback, status.hardware) {
                        (Some(sw), true) => format!("硬件编码失败时自动改用 {sw}"),
                        (None, true) => "没有可用的 CPU 备用编码器".into(),
                        (_, false) if state.get_use_gpu() => {
                            "未检测到可用的 GPU 编码器，将使用 CPU".into()
                        }
                        _ => "已关闭硬件加速".into(),
                    };
                    state.set_encoder_note(note.into());
                }
                Err(e) => {
                    state.set_encoder_name("不可用".into());
                    state.set_encoder_note(model::first_line(&e.to_string()).into());
                }
            }
        },
    );
}

/// 输入框变化后防抖扫描；`delay` 为 0 时立即扫描
fn schedule_scan(app: &Shared, delay: Duration) {
    let weak_app = Rc::downgrade(app);
    let a = app.borrow();
    if a.batch.is_some() {
        return;
    }
    a.scan_timer.start(
        TimerMode::SingleShot,
        delay.max(Duration::from_millis(1)),
        move || {
            if let Some(app) = weak_app.upgrade() {
                scan(&app);
            }
        },
    );
}

fn scan(app: &Shared) {
    let mut a = app.borrow_mut();
    let Some(window) = a.window.upgrade() else {
        return;
    };
    let state = window.global::<AppState>();
    a.scan_cancel.store(true, Ordering::Relaxed);
    let (options, errors) = read_options(&state);
    if errors
        .iter()
        .any(|(f, _)| matches!(f, Field::InputDir | Field::OutputDir))
    {
        a.files.clear();
        drop(a);
        sync_files(app, &window);
        state.set_scan_summary(SharedString::default());
        state.set_scanning(false);
        if !state.get_show_summary() {
            state.set_batch_status("就绪".into());
        }
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    a.scan_cancel = cancel.clone();
    drop(a);
    let generation = SCAN_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    state.set_scanning(true);
    if !state.get_show_summary() {
        state.set_batch_status("正在扫描…".into());
    }
    let weak = window.as_weak();
    std::thread::spawn(move || {
        let result = encoder::preview(&options, &cancel);
        let _ = weak.upgrade_in_event_loop(move |w| {
            if SCAN_GEN.load(Ordering::Relaxed) != generation {
                return;
            }
            let Some(app) = current_app() else { return };
            let state = w.global::<AppState>();
            state.set_scanning(false);
            if app.borrow().batch.is_some() {
                return;
            }
            match result {
                Ok(files) => {
                    let total: u64 = files.iter().map(|f| f.bytes).sum();
                    let existing = files
                        .iter()
                        .filter(|f| f.encode_exists || f.copy_exists)
                        .count();
                    let mut summary = format!("共 {} 个视频 · {}", files.len(), model::size(total));
                    if existing > 0 {
                        summary.push_str(&format!(" · {existing} 个已有输出，将跳过"));
                    }
                    state.set_scan_summary(summary.clone().into());
                    if !state.get_show_summary() {
                        state.set_batch_status(summary.into());
                    }
                    state.set_err_input(SharedString::default());
                    app.borrow_mut().files =
                        files.into_iter().map(FileState::from_preview).collect();
                }
                Err(encoder::Error::Cancelled) => return,
                Err(e) => {
                    app.borrow_mut().files.clear();
                    state.set_scan_summary(SharedString::default());
                    let msg = model::first_line(&e.to_string());
                    if !state.get_show_summary() {
                        state.set_batch_status(format!("扫描失败：{msg}").into());
                    }
                    state.set_err_input(msg.into());
                }
            }
            sync_files(&app, &w);
        });
    });
}

fn row(file: &FileState) -> FileRow {
    FileRow {
        name: file.name().into(),
        folder: file.folder().into(),
        size: model::size(file.bytes).into(),
        kind: file.kind as i32,
        status: file.status().into(),
        detail: file.detail.clone().into(),
        progress: file.progress,
    }
}

/// 全量重建文件列表（扫描后、批次开始和结束时）
fn sync_files(app: &Shared, window: &AppWindow) {
    let a = app.borrow();
    let rows: Vec<FileRow> = a.files.iter().map(row).collect();
    a.file_model.set_vec(rows);
    drop(a);
    rebuild_queue(app, window);
}

fn queue_matches(filter: i32, kind: Kind) -> bool {
    match filter {
        1 => matches!(kind, Kind::Pending | Kind::Active),
        2 => matches!(kind, Kind::Encoded | Kind::Copied),
        3 => kind == Kind::Skipped,
        4 => matches!(kind, Kind::Failed | Kind::Cancelled),
        _ => true,
    }
}

fn rebuild_queue(app: &Shared, window: &AppWindow) {
    let state = window.global::<AppState>();
    let filter = state.get_queue_filter();
    let mut a = app.borrow_mut();
    let map: Vec<usize> = a
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| queue_matches(filter, f.kind))
        .map(|(i, _)| i)
        .collect();
    let rows: Vec<FileRow> = map
        .iter()
        .map(|&i| a.file_model.row_data(i).unwrap_or_else(|| row(&a.files[i])))
        .collect();
    a.queue_map = map;
    state.set_queue_files(ModelRc::new(VecModel::from(rows)));
}

fn start(app: &Shared) {
    let Some(window) = app.borrow().window.upgrade() else {
        return;
    };
    let state = window.global::<AppState>();
    if app.borrow().batch.is_some() || !validate(&window) {
        if !validate(&window) {
            state.set_page(
                if state.get_err_input().is_empty() && state.get_err_output().is_empty() {
                    1
                } else {
                    0
                },
            );
        }
        return;
    }
    let (options, _) = read_options(&state);
    settings::save(&state);
    let bitrate_label = (!state.get_crf_mode()).then(|| state.get_bitrate().trim().to_uppercase());
    let cancel = Arc::new(AtomicBool::new(false));
    let batch = {
        let mut a = app.borrow_mut();
        a.scan_cancel.store(true, Ordering::Relaxed);
        SCAN_GEN.fetch_add(1, Ordering::Relaxed);
        a.cancel = cancel.clone();
        for f in &mut a.files {
            if f.kind != Kind::Pending {
                *f = FileState {
                    kind: Kind::Pending,
                    progress: 0.0,
                    detail: String::new(),
                    output: None,
                    log: Vec::new(),
                    ..f.clone()
                };
            }
        }
        let batch = Arc::new(Mutex::new(Batch::new(
            options.clone(),
            bitrate_label,
            a.files.clone(),
        )));
        a.batch = Some(batch.clone());
        batch
    };
    {
        let mut a = app.borrow_mut();
        a.logs.clear();
        a.log_model.set_vec(Vec::<LogLine>::new());
    }
    sync_files(app, &window);
    state.set_running(true);
    state.set_cancelling(false);
    state.set_show_summary(false);
    state.set_scanning(false);
    state.set_count_encoded(0);
    state.set_count_copied(0);
    state.set_count_skipped(0);
    state.set_count_failed(0);
    state.set_batch_progress(0.0);
    state.set_queue_filter(0);
    state.set_page(2);

    let header = match options.rate {
        Rate::Crf(c) => format!(
            "✓ 使用 CRF 模式，CRF 值：{c}，最大处理轮数：{}",
            options.rounds
        ),
        Rate::Bitrate(_) => format!(
            "✓ 使用固定码率模式，目标码率：{}",
            state.get_bitrate().trim()
        ),
    };
    batch.lock().unwrap().log_message(header, Level::Info);

    let worker = batch.clone();
    std::thread::Builder::new()
        .name("encoder".into())
        .spawn(move || {
            let result = encoder::run(&options, &cancel, |event| {
                worker.lock().unwrap().apply(event)
            });
            let mut b = worker.lock().unwrap();
            b.result = Some(result.map_err(|e| match e {
                encoder::Error::Validation(_) => "设置无效，请检查编码设置".to_owned(),
                e => e.to_string(),
            }));
            b.changed = true;
        })
        .expect("spawn encoder thread");

    // 每 100 ms 把后台状态合并到界面，进度刷新不超过 10 Hz
    let weak_app = Rc::downgrade(app);
    app.borrow()
        .sync_timer
        .start(TimerMode::Repeated, Duration::from_millis(100), move || {
            if let Some(app) = weak_app.upgrade() {
                sync_batch(&app);
            }
        });
}

fn push_logs(app: &Shared, entries: Vec<LogEntry>) {
    if entries.is_empty() {
        return;
    }
    let mut a = app.borrow_mut();
    for e in entries {
        if a.logs.len() >= model::LOG_LIMIT {
            a.logs.pop_front();
        }
        a.logs.push_back(e);
    }
    drop(a);
    rebuild_logs(app);
}

fn rebuild_logs(app: &Shared) {
    let a = app.borrow();
    let Some(window) = a.window.upgrade() else {
        return;
    };
    let filter = window.global::<AppState>().get_log_filter().to_lowercase();
    let lines: Vec<LogLine> = a
        .logs
        .iter()
        .filter(|e| filter.is_empty() || e.text.to_lowercase().contains(&filter))
        .map(|e| LogLine {
            text: e.text.clone().into(),
            level: e.level as i32,
        })
        .collect();
    a.log_model.set_vec(lines);
}

fn sync_batch(app: &Shared) {
    let Some(batch) = app.borrow().batch.clone() else {
        return;
    };
    let Some(window) = app.borrow().window.upgrade() else {
        return;
    };
    let state = window.global::<AppState>();

    let (logs, dirty, result) = {
        let mut b = batch.lock().unwrap();
        if !b.changed {
            return;
        }
        b.changed = false;
        let logs = std::mem::take(&mut b.new_logs);
        let dirty: Vec<(usize, FileState)> = std::mem::take(&mut b.dirty_files)
            .into_iter()
            .map(|i| (i, b.files[i].clone()))
            .collect();

        state.set_batch_status(if state.get_cancelling() {
            "正在停止…".into()
        } else {
            b.status.clone().into()
        });
        state.set_batch_progress(b.progress());
        state.set_count_encoded(b.counts.encoded as i32);
        state.set_count_copied(b.counts.copied as i32);
        state.set_count_skipped(b.counts.skipped as i32);
        state.set_count_failed(b.counts.failed as i32);
        match &b.current {
            Some(c) => {
                state.set_has_current(true);
                state.set_current_name(b.files[c.index].name().into());
                state.set_current_meta(b.current_meta().into());
                state.set_current_stage(c.stage.map_or(0, |s| s as i32));
                // CRF 模式在收到 Sampling 事件前默认显示采样步骤
                let before_sampling = matches!(c.stage, None | Some(model::Stage::Probe));
                state.set_current_sampling_enabled(
                    c.sampling_enabled
                        || (before_sampling && matches!(b.options.rate, Rate::Crf(_))),
                );
                let (p, text, eta) = b.current_progress();
                state.set_current_progress(p);
                state.set_current_progress_text(text.into());
                state.set_current_eta(eta.into());
                let samples: Vec<SampleItem> = c
                    .samples
                    .iter()
                    .map(|s| SampleItem {
                        label: s.label.clone().into(),
                        benefit: s.benefit,
                        ok: s.ok,
                    })
                    .collect();
                state.set_current_samples(ModelRc::new(VecModel::from(samples)));
                state.set_current_estimate(c.estimate.clone().into());
                state.set_current_estimate_warn(c.estimate_warn);
                state.set_current_sizes(c.sizes.join("\n").into());
            }
            None => state.set_has_current(false),
        }
        (logs, dirty, b.result.take())
    };

    let any_dirty = !dirty.is_empty();
    {
        let mut a = app.borrow_mut();
        for (i, file) in dirty {
            if i < a.files.len() {
                a.files[i] = file;
            } else {
                a.files.push(file);
            }
            let r = row(&a.files[i]);
            if i < a.file_model.row_count() {
                a.file_model.set_row_data(i, r);
            } else {
                a.file_model.push(r);
            }
        }
    }
    push_logs(app, logs);
    if any_dirty {
        rebuild_queue(app, &window);
    }

    if let Some(result) = result {
        finish_batch(app, &window, result);
    }
}

fn finish_batch(app: &Shared, window: &AppWindow, result: Result<encoder::Summary, String>) {
    let state = window.global::<AppState>();
    let quit = {
        let mut a = app.borrow_mut();
        a.sync_timer.stop();
        a.batch = None;
        a.quit_when_idle
    };
    state.set_running(false);
    state.set_cancelling(false);
    state.set_has_current(false);
    state.set_show_summary(true);
    let (title, text, level) = match &result {
        Ok(s) => {
            let detail = format!(
                "编码 {} · 复制 {} · 跳过 {} · 失败 {}",
                s.encoded, s.copied, s.skipped, s.failed
            );
            if s.cancelled {
                (
                    "已取消".to_owned(),
                    format!("已停止处理，未完成的文件已清理临时文件。{detail}"),
                    Level::Warning,
                )
            } else if s.failed > 0 {
                ("处理完成，有文件失败".to_owned(), detail, Level::Error)
            } else {
                ("处理完成".to_owned(), detail, Level::Success)
            }
        }
        Err(e) => (
            "未能开始处理".to_owned(),
            model::first_line(e),
            Level::Error,
        ),
    };
    state.set_summary_title(title.clone().into());
    state.set_summary_text(text.clone().into());
    state.set_batch_status(format!("{title} · {text}").into());
    let separator = encoder::SEPARATOR.to_owned();
    let mut lines = vec![
        LogEntry {
            text: separator,
            level: Level::Info,
        },
        LogEntry {
            text: format!("{title}！{text}"),
            level,
        },
    ];
    if let Err(e) = &result {
        lines.extend(e.lines().skip(1).map(|l| LogEntry {
            text: l.to_owned(),
            level: Level::Error,
        }));
    }
    push_logs(app, lines);
    sync_files(app, window);

    if quit {
        let _ = slint::quit_event_loop();
        return;
    }
    if let Ok(s) = &result
        && !s.cancelled
        && s.encoded + s.copied > 0
        && state.get_notify_open_output()
    {
        open_output(app);
    }
    if result.is_err() {
        refresh_environment(window);
    }
}

fn open_output(app: &Shared) {
    let a = app.borrow();
    let Some(window) = a.window.upgrade() else {
        return;
    };
    let state = window.global::<AppState>();
    let target = if state.get_use_output_dir() && !state.get_output_dir().trim().is_empty() {
        PathBuf::from(state.get_output_dir().trim())
    } else {
        PathBuf::from(state.get_input_dir().trim())
    };
    if target.is_dir() {
        let _ = open::that_detached(target);
    }
}

fn show_detail(app: &Shared, index: usize) {
    let a = app.borrow();
    let Some(window) = a.window.upgrade() else {
        return;
    };
    let Some(file) = a.files.get(index) else {
        return;
    };
    let mut text = String::new();
    let mut line = |k: &str, v: String| text.push_str(&format!("{k}：{v}\n"));
    line("源文件", file.source.display().to_string());
    line("大小", model::size(file.bytes));
    line("状态", file.status().to_owned());
    if !file.detail.is_empty() {
        line("说明", file.detail.clone());
    }
    match &file.output {
        Some(p) => line("输出", p.display().to_string()),
        None if !file.encode_output.as_os_str().is_empty() => {
            line("计划输出", file.encode_output.display().to_string())
        }
        None => {}
    }
    if let Some(info) = file.media {
        if let Some(d) = info.duration {
            line("时长", format!("{} ({d:.1}s)", model::clock(d)));
        }
        if let Some(b) = info.video_bitrate {
            line("视频码率", model::bitrate(b));
        }
        if let Some(b) = info.audio_bitrate {
            line("音频码率", model::bitrate(b));
        }
    }
    if !file.log.is_empty() {
        text.push_str("\n处理记录\n");
        for l in &file.log {
            text.push_str(l);
            text.push('\n');
        }
    } else if file.media.is_none()
        && file.kind == Kind::Pending
        && !file.detail.starts_with("无法读取")
    {
        text.push_str("\n正在读取媒体信息…\n");
    }
    let state = window.global::<AppState>();
    state.set_detail_title(file.name().into());
    state.set_detail_text(text.trim_end().into());
    state.set_detail_open(true);
    let needs_probe =
        file.media.is_none() && file.kind == Kind::Pending && !file.detail.starts_with("无法读取");
    let path = file.source.clone();
    drop(a);
    app.borrow_mut().detail_index = Some(index);

    // 预览阶段只读大小；时长和码率在打开详情时再用 FFprobe 查询
    if needs_probe {
        background(
            &window,
            move || encoder::probe_file(&path, &AtomicBool::new(false)),
            move |_, result| {
                let Some(app) = current_app() else { return };
                let mut a = app.borrow_mut();
                if let Some(f) = a.files.get_mut(index) {
                    match result {
                        Ok(info) => f.media = Some(info),
                        Err(e) => {
                            f.detail =
                                format!("无法读取媒体信息：{}", model::first_line(&e.to_string()))
                        }
                    }
                }
                let reopen = a.detail_index == Some(index)
                    && a.window
                        .upgrade()
                        .is_some_and(|w| w.global::<AppState>().get_detail_open());
                drop(a);
                if reopen {
                    show_detail(&app, index);
                }
            },
        );
    }
}

fn set_input_directory(app: &Shared, window: &AppWindow, path: &Path) {
    if app.borrow().batch.is_some() {
        return;
    }
    let state = window.global::<AppState>();
    state.set_input_dir(path.display().to_string().into());
    state.set_show_summary(false);
    state.set_count_encoded(0);
    state.set_count_copied(0);
    state.set_count_skipped(0);
    state.set_count_failed(0);
    state.set_batch_progress(0.0);
    state.set_queue_filter(0);
    validate(window);
    settings::save(&state);
    schedule_scan(app, Duration::ZERO);
}

fn clear_drag_overlay(state: &AppState<'_>) {
    if state.get_drag_hover() {
        state.set_drag_hover(false);
    }
}

fn apply_drag_overlay(state: &AppState<'_>, feedback: DropFeedback) {
    match feedback {
        DropFeedback::Accept { display, .. } => {
            state.set_drag_valid(true);
            state.set_drag_title("松开以设为输入目录".into());
            state.set_drag_text(display.into());
        }
        DropFeedback::Reject { title, detail } => {
            state.set_drag_valid(false);
            state.set_drag_title(title.into());
            state.set_drag_text(detail.into());
        }
    }
    state.set_drag_hover(true);
}

fn setup_file_drop(window: &AppWindow, app: &Shared) {
    let weak_win = window.as_weak();
    let weak_app = Rc::downgrade(app);
    let paths: Rc<RefCell<(Vec<PathBuf>, Vec<PathBuf>)>> = Rc::default();
    let settle_timer = Timer::default();

    window
        .window()
        .on_winit_window_event(move |_, event| match event {
            WindowEvent::HoveredFile(path) => {
                let Some(win) = weak_win.upgrade() else {
                    return EventResult::Propagate;
                };
                let state = win.global::<AppState>();
                if !model::drop_page_active(state.get_page(), state.get_detail_open()) {
                    paths.borrow_mut().0.clear();
                    clear_drag_overlay(&state);
                    return EventResult::Propagate;
                }
                let feedback = {
                    let mut p = paths.borrow_mut();
                    if !p.0.contains(path) {
                        p.0.push(path.clone());
                    }
                    model::evaluate_drop_paths(&p.0, state.get_running(), Path::is_dir)
                };
                if let Some(feedback) = feedback {
                    apply_drag_overlay(&state, feedback);
                }
                EventResult::Propagate
            }
            WindowEvent::HoveredFileCancelled | WindowEvent::Focused(false) => {
                paths.borrow_mut().0.clear();
                if let Some(win) = weak_win.upgrade() {
                    clear_drag_overlay(&win.global::<AppState>());
                }
                EventResult::Propagate
            }
            WindowEvent::DroppedFile(path) => {
                let Some(win) = weak_win.upgrade() else {
                    return EventResult::Propagate;
                };
                let state = win.global::<AppState>();
                clear_drag_overlay(&state);
                let active = model::drop_page_active(state.get_page(), state.get_detail_open());
                {
                    let mut p = paths.borrow_mut();
                    p.0.clear();
                    if !active {
                        p.1.clear();
                        return EventResult::Propagate;
                    }
                    if !p.1.contains(path) {
                        p.1.push(path.clone());
                    }
                }
                let paths = paths.clone();
                let weak_win = weak_win.clone();
                let weak_app = weak_app.clone();
                settle_timer.start(TimerMode::SingleShot, Duration::from_millis(1), move || {
                    let dropped = std::mem::take(&mut paths.borrow_mut().1);
                    let (Some(win), Some(app)) = (weak_win.upgrade(), weak_app.upgrade()) else {
                        return;
                    };
                    let state = win.global::<AppState>();
                    if !model::drop_page_active(state.get_page(), state.get_detail_open()) {
                        return;
                    }
                    if let Some(DropFeedback::Accept { dir, .. }) =
                        model::evaluate_drop_paths(&dropped, state.get_running(), Path::is_dir)
                    {
                        set_input_directory(&app, &win, &dir);
                    }
                });
                EventResult::Propagate
            }
            _ => EventResult::Propagate,
        });
}

fn pick_folder(window: &AppWindow, title: &str, current: &str) -> Option<String> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    let current = PathBuf::from(current.trim());
    if current.is_dir() {
        dialog = dialog.set_directory(current);
    }
    let _ = window; // rfd 在各平台自行选择父窗口
    dialog.pick_folder().map(|p| p.display().to_string())
}

fn connect(window: &AppWindow, app: &Shared) {
    let state = window.global::<AppState>();
    let w = window.as_weak();

    let (a, ww) = (app.clone(), w.clone());
    state.on_browse_input(move || {
        let Some(win) = ww.upgrade() else { return };
        let state = win.global::<AppState>();
        if let Some(path) = pick_folder(&win, "选择输入目录", &state.get_input_dir()) {
            set_input_directory(&a, &win, Path::new(&path));
        }
    });
    let (a, ww) = (app.clone(), w.clone());
    state.on_browse_output(move || {
        let Some(win) = ww.upgrade() else { return };
        let state = win.global::<AppState>();
        let start = if state.get_output_dir().is_empty() {
            state.get_input_dir()
        } else {
            state.get_output_dir()
        };
        if let Some(path) = pick_folder(&win, "选择输出目录", &start) {
            state.set_output_dir(path.into());
            validate(&win);
            schedule_scan(&a, Duration::ZERO);
        }
    });
    let a = app.clone();
    state.on_rescan(move || schedule_scan(&a, Duration::ZERO));
    let (a, ww) = (app.clone(), w.clone());
    state.on_settings_changed(move || {
        let Some(win) = ww.upgrade() else { return };
        validate(&win);
        // 只有路径类设置影响扫描结果；打字时防抖 400 ms
        schedule_scan(&a, Duration::from_millis(400));
    });
    let a = app.clone();
    state.on_start(move || start(&a));
    let (a, ww) = (app.clone(), w.clone());
    state.on_cancel(move || {
        a.borrow().cancel.store(true, Ordering::Relaxed);
        if let Some(win) = ww.upgrade() {
            win.global::<AppState>().set_cancelling(true);
            win.global::<AppState>()
                .set_batch_status("正在停止…".into());
        }
    });
    let ww = w.clone();
    state.on_refresh_env(move || {
        if let Some(win) = ww.upgrade() {
            refresh_environment(&win);
            probe_encoder(&win);
        }
    });
    let ww = w.clone();
    state.on_probe_encoder(move || {
        if let Some(win) = ww.upgrade() {
            probe_encoder(&win);
        }
    });
    state.on_open_download_page(|| {
        let _ = open::that_detached(encoder::FFMPEG_DOWNLOAD_URL);
    });
    let ww = w.clone();
    state.on_open_tool_dir(move || {
        let Some(win) = ww.upgrade() else { return };
        let dir = PathBuf::from(win.global::<AppState>().get_tool_dir().as_str());
        if !dir.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(&dir);
            let _ = open::that_detached(dir);
        }
    });
    let a = app.clone();
    state.on_open_output(move || open_output(&a));
    let a = app.clone();
    state.on_all_logs(move || {
        let a = a.borrow();
        let mut text = String::new();
        for e in &a.logs {
            text.push_str(&e.text);
            text.push('\n');
        }
        text.into()
    });
    let ww = w.clone();
    state.on_copy_to_clipboard(move |text| {
        if let Some(win) = ww.upgrade() {
            win.invoke_copy_text(text);
        }
    });
    let a = app.clone();
    state.on_clear_logs(move || {
        let mut b = a.borrow_mut();
        b.logs.clear();
        b.log_model.set_vec(Vec::<LogLine>::new());
    });
    let a = app.clone();
    state.on_log_filter_changed(move || rebuild_logs(&a));
    let (a, ww) = (app.clone(), w.clone());
    state.on_queue_filter_changed(move || {
        if let Some(win) = ww.upgrade() {
            rebuild_queue(&a, &win);
        }
    });
    let ww = w.clone();
    state.on_appearance_changed(move || {
        if let Some(win) = ww.upgrade() {
            apply_appearance(&win);
            settings::save(&win.global::<AppState>());
        }
    });
    let a = app.clone();
    state.on_show_file_detail(move |i| show_detail(&a, i.max(0) as usize));
    let a = app.clone();
    state.on_show_queue_detail(move |i| {
        let index = a.borrow().queue_map.get(i.max(0) as usize).copied();
        if let Some(index) = index {
            show_detail(&a, index);
        }
    });
}
