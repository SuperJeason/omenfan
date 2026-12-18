//! 便携配置：优先读写 exe 同目录的 omenfan.ini，目录不可写时回退到 %LOCALAPPDATA%\omenfan\omenfan.ini。

use std::fs;
use std::path::PathBuf;

use crate::engine::{clamp_pct, Mode};

#[derive(Clone, Copy, Debug)]
pub struct SavedConfig {
    pub mode: Mode,
    pub manual: i32,
    pub auto_check_update: bool,
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("omenfan.ini"));
        }
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    out.push(base.join("omenfan").join("omenfan.ini"));
    out
}

pub fn load() -> Option<SavedConfig> {
    for path in candidate_paths() {
        if let Ok(text) = fs::read_to_string(&path) {
            if let Some(cfg) = parse(&text) {
                return Some(cfg);
            }
        }
    }
    None
}

fn parse_bool(value: &str, default: bool) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

fn parse(text: &str) -> Option<SavedConfig> {
    let mut mode = Mode::Auto;
    let mut manual: Option<i32> = None;
    let mut auto_check_update = true;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "mode" => match value.to_ascii_lowercase().as_str() {
                "manual" => mode = Mode::Manual,
                "auto" => mode = Mode::Auto,
                _ => {}
            },
            "manual" => {
                if let Ok(n) = value.parse::<i32>() {
                    manual = Some(clamp_pct(n));
                }
            }
            "auto_check_update" => auto_check_update = parse_bool(value, auto_check_update),
            _ => {}
        }
    }
    manual.map(|manual| SavedConfig {
        mode,
        manual,
        auto_check_update,
    })
}

pub fn save(mode: Mode, manual: i32, auto_check_update: bool) -> bool {
    let manual = clamp_pct(manual);
    let mode_str = match mode {
        Mode::Manual => "manual",
        _ => "auto",
    };
    let content = format!(
        "mode={mode_str}\nmanual={manual}\nauto_check_update={}\n",
        if auto_check_update { 1 } else { 0 }
    );
    for path in candidate_paths() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::write(&path, &content).is_ok() {
            return true;
        }
    }
    false
}
