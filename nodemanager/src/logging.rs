//! Console plus size-rotated file logging, in the line format earlier agents used.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Mutex;

use log::{Level, LevelFilter, Log, Metadata, Record};

const MAX_BYTES: u64 = 5 * 1024 * 1024;
const MAX_FILES: u32 = 100;

struct RotatingFile {
    path: PathBuf,
    file: Option<File>,
    size: u64,
}

impl RotatingFile {
    fn open(path: PathBuf) -> Self {
        let mut this = Self { path, file: None, size: 0 };
        this.reopen();
        this
    }

    fn reopen(&mut self) {
        // Task messages can carry job output, so the log is not world-readable.
        self.file = OpenOptions::new().create(true).append(true).mode(0o640).open(&self.path).ok();
        self.size = 0;
        if let Some(f) = &self.file {
            let _ = f.set_permissions(fs::Permissions::from_mode(0o640));
            self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }

    fn numbered(&self, n: u32) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{n}"));
        name.into()
    }

    fn write(&mut self, line: &str) {
        if self.size + line.len() as u64 > MAX_BYTES && self.size > 0 {
            for n in (1..MAX_FILES).rev() {
                let _ = fs::rename(self.numbered(n), self.numbered(n + 1));
            }
            let _ = fs::rename(&self.path, self.numbered(1));
            self.reopen();
        }
        if let Some(f) = &mut self.file
            && f.write_all(line.as_bytes()).is_ok()
        {
            self.size += line.len() as u64;
        }
    }
}

struct Logger {
    file: Mutex<RotatingFile>,
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        m.target().starts_with("nodemanager") || m.level() <= Level::Warn
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            Level::Error => "error",
            Level::Warn => "warning",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        };
        let now = chrono::Local::now().format("%m/%d %H:%M:%S%.3f");
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        let line = format!("[{now}] {tid} {level}: {}\n", record.args());
        let _ = std::io::stdout().write_all(line.as_bytes());
        self.file.lock().unwrap().write(&line);
    }

    fn flush(&self) {}
}

/// `level` uses the numbering of the `LogLevel` setting: 0 trace, 1 debug, 2 info, 3 warning, 4 and 5 error, 6 off.
pub fn init(level: i64) {
    let filter = match level {
        0 => LevelFilter::Trace,
        1 => LevelFilter::Debug,
        2 => LevelFilter::Info,
        3 => LevelFilter::Warn,
        4 | 5 => LevelFilter::Error,
        6 => LevelFilter::Off,
        _ => LevelFilter::Info,
    };
    let _ = fs::create_dir_all("logs");
    let logger = Logger { file: Mutex::new(RotatingFile::open("logs/nodemanager".into())) };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(filter);
    }
}
