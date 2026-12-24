use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};
use zdirstat::telemetry::Mode;

static LOG: OnceLock<Mutex<File>> = OnceLock::new();

pub fn directory() -> PathBuf {
    #[cfg(windows)]
    let directory = std::env::temp_dir().join("zdirstat");
    #[cfg(not(windows))]
    let directory = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::home_dir()
                .filter(|home| home.is_absolute() && home.is_dir())
                .map(|home| home.join(".local/state"))
        })
        .unwrap_or_else(std::env::temp_dir)
        .join("zdirstat/logs");
    directory
}

pub fn initialize(mode: Mode) {
    let label = match mode {
        Mode::Cli => "cli",
        Mode::Tui => "tui",
        Mode::ForegroundServer => "cli",
        Mode::Daemon => return,
    };
    let directory = directory();
    let result = (|| -> std::io::Result<()> {
        fs::create_dir_all(&directory)?;
        let path: PathBuf = directory.join(format!("{label}.{}.log", std::process::id()));
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let _ = LOG.set(Mutex::new(file));
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!(
            "zdirstat: could not open process log in {}: {error}",
            directory.display()
        );
    }
}

pub fn record(message: &str) {
    if let Some(log) = LOG.get()
        && let Ok(mut file) = log.lock()
        && let Err(error) = writeln!(file, "{message}")
    {
        eprintln!("zdirstat: could not write process log: {error}");
    }
}

/// Keep foreground diagnostics visible while retaining them in the PID log.
pub fn diagnostic(message: std::fmt::Arguments<'_>) {
    let message = message.to_string();
    record(&format!("diagnostic: {}", crate::escape_controls(&message)));
    eprintln!("{message}");
}
