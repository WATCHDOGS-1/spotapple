use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct LogState {
    path: PathBuf,
    verbose: bool,
}

static LOGGER: OnceLock<Mutex<LogState>> = OnceLock::new();

pub fn init(path: PathBuf, verbose: bool) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > MAX_LOG_BYTES {
            let backup = path.with_extension("log.1");
            let _ = fs::rename(&path, backup);
        }
    }
    let _ = LOGGER.set(Mutex::new(LogState { path, verbose }));
}

pub fn is_verbose() -> bool {
    LOGGER
        .get()
        .and_then(|m| m.lock().ok().map(|s| s.verbose))
        .unwrap_or(false)
}

pub fn info(msg: &str) {
    write_line(msg, false);
}

pub fn verbose(msg: &str) {
    if is_verbose() {
        write_line(msg, false);
    }
}

pub fn error(msg: &str) {
    write_line(msg, true);
}

fn write_line(msg: &str, is_err: bool) {
    if is_err {
        eprintln!("{msg}");
    } else {
        println!("{msg}");
    }
    let Some(lock) = LOGGER.get() else {
        return;
    };
    let Ok(state) = lock.lock() else {
        return;
    };
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&state.path)
    {
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}
