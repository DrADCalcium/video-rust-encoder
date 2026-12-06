//! 记住上次的目录和编码设置，存为系统配置目录下的 JSON。

use std::path::PathBuf;

use serde_json::{Map, Value, json};

use crate::AppState;

fn path() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }?;
    Some(base.join("video-rust-encoder").join("gui.json"))
}

pub fn load(state: &AppState<'_>) {
    let Some(text) = path().and_then(|p| std::fs::read_to_string(p).ok()) else {
        return;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    let s = |k: &str| map.get(k).and_then(Value::as_str).map(str::to_owned);
    let b = |k: &str| map.get(k).and_then(Value::as_bool);
    let i = |k: &str| map.get(k).and_then(Value::as_i64).map(|v| v as i32);
    if let Some(v) = s("input_dir") {
        state.set_input_dir(v.into());
    }
    if let Some(v) = s("output_dir") {
        state.set_output_dir(v.into());
    }
    if let Some(v) = b("use_output_dir") {
        state.set_use_output_dir(v);
    }
    if let Some(v) = b("recursive") {
        state.set_recursive(v);
    }
    if let Some(v) = b("copy_skipped") {
        state.set_copy_skipped(v);
    }
    if let Some(v) = i("codec").filter(|v| (0..=2).contains(v)) {
        state.set_codec(v);
    }
    if let Some(v) = b("use_gpu") {
        state.set_use_gpu(v);
    }
    if let Some(v) = b("crf_mode") {
        state.set_crf_mode(v);
    }
    if let Some(v) = s("bitrate") {
        state.set_bitrate(v.into());
    }
    if let Some(v) = i("crf").filter(|v| (0..=51).contains(v)) {
        state.set_crf(v);
    }
    if let Some(v) = i("rounds").filter(|v| *v >= 1) {
        state.set_rounds(v);
    }
    if let Some(v) = s("min_benefit") {
        state.set_min_benefit(v.into());
    }
    if let Some(v) = i("max_samples").filter(|v| *v >= 1) {
        state.set_max_samples(v);
    }
    if let Some(v) = i("appearance").filter(|v| (0..=2).contains(v)) {
        state.set_appearance(v);
    }
    if let Some(v) = b("open_output") {
        state.set_notify_open_output(v);
    }
}

pub fn save(state: &AppState<'_>) {
    let Some(path) = path() else { return };
    let mut map = Map::new();
    map.insert("input_dir".into(), json!(state.get_input_dir().as_str()));
    map.insert("output_dir".into(), json!(state.get_output_dir().as_str()));
    map.insert("use_output_dir".into(), json!(state.get_use_output_dir()));
    map.insert("recursive".into(), json!(state.get_recursive()));
    map.insert("copy_skipped".into(), json!(state.get_copy_skipped()));
    map.insert("codec".into(), json!(state.get_codec()));
    map.insert("use_gpu".into(), json!(state.get_use_gpu()));
    map.insert("crf_mode".into(), json!(state.get_crf_mode()));
    map.insert("bitrate".into(), json!(state.get_bitrate().as_str()));
    map.insert("crf".into(), json!(state.get_crf()));
    map.insert("rounds".into(), json!(state.get_rounds()));
    map.insert(
        "min_benefit".into(),
        json!(state.get_min_benefit().as_str()),
    );
    map.insert("max_samples".into(), json!(state.get_max_samples()));
    map.insert("appearance".into(), json!(state.get_appearance()));
    map.insert("open_output".into(), json!(state.get_notify_open_output()));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, Value::Object(map).to_string());
}
