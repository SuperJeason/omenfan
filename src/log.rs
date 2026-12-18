//! 极简日志：追加到 %LOCALAPPDATA%\omenfan\omenfan.log。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

fn path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("omenfan").join("omenfan.log")
}

static LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub fn line(msg: &str) {
    let lock = LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock();
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "[{secs}] [{}] {msg}", std::process::id());
    }
}
