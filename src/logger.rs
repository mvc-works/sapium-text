use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB per file
const MAX_ROTATED_FILES: usize = 4; // sapium-text.log + .1 .. .4 (5 files total)

struct LoggerState {
    path: PathBuf,
    file: Option<File>,
    current_size: u64,
}

static LOGGER: OnceLock<Mutex<LoggerState>> = OnceLock::new();

pub fn log_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("SAPIUM_LOG_DIR")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join("Library/Logs/SapiumText");
    }
    std::env::temp_dir().join("SapiumText")
}

pub fn log_file_path() -> PathBuf {
    log_dir().join("sapium-text.log")
}

pub fn init() {
    let _ = LOGGER.get_or_init(|| {
        let path = log_file_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let current_size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        Mutex::new(LoggerState {
            path,
            file,
            current_size,
        })
    });
}

fn rotate_files(base: &Path, max_backups: usize) {
    // Remove oldest backup
    let oldest = PathBuf::from(format!("{}.{max_backups}", base.display()));
    let _ = fs::remove_file(&oldest);

    // Shift .(i) -> .(i+1)
    for i in (1..max_backups).rev() {
        let from = PathBuf::from(format!("{}.{i}", base.display()));
        let to = PathBuf::from(format!("{}.{}", base.display(), i + 1));
        if from.exists() {
            let _ = fs::rename(&from, &to);
        }
    }

    // Move base -> base.1
    if base.exists() {
        let first = PathBuf::from(format!("{}.1", base.display()));
        let _ = fs::rename(base, &first);
    }
}

fn format_timestamp_utc() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();

    // Civil date conversion from Unix epoch seconds (Howard Hinnant's algorithm)
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    let tod = secs.rem_euclid(86_400);
    let hour = tod / 3600;
    let min = (tod % 3600) / 60;
    let sec = tod % 60;

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

pub fn write_log(level: &str, target: &str, msg: &str) {
    init();
    let Some(lock) = LOGGER.get() else {
        return;
    };
    let Ok(mut state) = lock.lock() else {
        return;
    };

    let ts = format_timestamp_utc();
    let pid = std::process::id();
    let line = format!("[{ts}] [pid:{pid}] [{level}] [{target}] {msg}\n");
    let bytes = line.as_bytes();

    if state.current_size + (bytes.len() as u64) > MAX_LOG_BYTES {
        state.file = None;
        rotate_files(&state.path, MAX_ROTATED_FILES);
        state.file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&state.path)
            .ok();
        state.current_size = 0;
    }

    if let Some(file) = state.file.as_mut()
        && file.write_all(bytes).is_ok()
    {
        let _ = file.flush();
        state.current_size += bytes.len() as u64;
    }
}

pub fn info(target: &str, msg: impl AsRef<str>) {
    write_log("INFO", target, msg.as_ref());
}

pub fn warn(target: &str, msg: impl AsRef<str>) {
    write_log("WARN", target, msg.as_ref());
}

pub fn error(target: &str, msg: impl AsRef<str>) {
    write_log("ERROR", target, msg.as_ref());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_files_in_order() {
        let dir = std::env::temp_dir().join(format!("sapium-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base = dir.join("sapium-text.log");

        fs::write(&base, "first").unwrap();
        rotate_files(&base, 2);
        assert_eq!(fs::read_to_string(dir.join("sapium-text.log.1")).unwrap(), "first");

        fs::write(&base, "second").unwrap();
        rotate_files(&base, 2);
        assert_eq!(fs::read_to_string(dir.join("sapium-text.log.1")).unwrap(), "second");
        assert_eq!(fs::read_to_string(dir.join("sapium-text.log.2")).unwrap(), "first");

        let _ = fs::remove_dir_all(&dir);
    }
}
