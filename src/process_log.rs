use std::{
    path::PathBuf,
    sync::{Mutex, OnceLock},
};
use zdirstat::{daemon::service::Log, telemetry::Mode};

static LOG: OnceLock<Mutex<Log>> = OnceLock::new();

pub fn initialize(mode: Mode) {
    if matches!(mode, Mode::Daemon) {
        return;
    }
    #[cfg(windows)]
    let directory = {
        let variable = if zdirstat::util::elevation::is_elevated().unwrap_or(true) {
            "PROGRAMDATA"
        } else {
            "LOCALAPPDATA"
        };
        let Some(base) = std::env::var_os(variable)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        else {
            return;
        };
        base.join("zdirstat/logs")
    };
    #[cfg(not(windows))]
    let directory = if zdirstat::util::elevation::is_elevated().unwrap_or(true) {
        #[cfg(target_os = "macos")]
        {
            PathBuf::from("/Library/Logs/zdirstat")
        }
        #[cfg(not(target_os = "macos"))]
        {
            PathBuf::from("/var/log/zdirstat")
        }
    } else {
        let Some(base) = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::home_dir()
                    .filter(|path| path.is_absolute())
                    .map(|home| home.join(".local/state"))
            })
        else {
            return;
        };
        base.join("zdirstat/logs")
    };
    if let Ok(file) = Log::open(&directory) {
        let _ = LOG.set(Mutex::new(file));
    }
}

pub fn record(message: &str) {
    if let Some(log) = LOG.get()
        && let Ok(mut file) = log.lock()
    {
        let _ = file.write(format!("{message}\n").as_bytes());
    }
}
