use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};
use zdirstat::telemetry::Mode;

static LOG: OnceLock<Mutex<File>> = OnceLock::new();

pub fn initialize(mode: Mode) {
    let label = match mode {
        Mode::Cli => "cli",
        Mode::Tui => "tui",
        Mode::ForegroundServer => "cli",
        Mode::Daemon => return,
    };
    #[cfg(windows)]
    let directory = std::env::temp_dir().join("zdirstat");
    #[cfg(not(windows))]
    let directory = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/state")))
        .unwrap_or_else(std::env::temp_dir)
        .join("zdirstat/logs");
    if fs::create_dir_all(&directory).is_ok() {
        let path: PathBuf = directory.join(format!("{label}.{}.log", std::process::id()));
        if let Ok(file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = LOG.set(Mutex::new(file));
        }
    }
}

pub fn record(message: &str) {
    if let Some(log) = LOG.get()
        && let Ok(mut file) = log.lock()
    {
        let _ = writeln!(file, "{message}");
    }
}
