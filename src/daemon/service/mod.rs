//! Service process lifetime and filesystem control records. Supervisor scripts
//! use records in their own data directory and confirm readiness via the API.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};

mod logging;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_cpu;
#[cfg(windows)]
mod windows_security;
pub use logging::{Log, LogGuard};
#[cfg(windows)]
pub use windows_cpu::limit_cpu;
#[cfg(windows)]
pub use windows_security::validate_privileged_directory;

pub type RunError = Box<dyn std::error::Error + Send + Sync>;
pub type RunResult = Result<(), RunError>;

#[derive(Clone, Default)]
pub struct Shutdown {
    requested: Arc<AtomicBool>,
    #[cfg(windows)]
    status: Option<windows_service::service_control_handler::ServiceStatusHandle>,
}

impl Shutdown {
    /// Detect the manager that actually launched this process. A foreground
    /// `zdirstat service` invocation alone is not evidence of a service.
    pub fn is_managed(
        &self,
        manager: &str,
        name: &str,
        scope: &str,
        explicit_manager: bool,
    ) -> bool {
        #[cfg(windows)]
        {
            let _ = name;
            // The SCM control handler is registered only for a real service.
            return self.status.is_some()
                || (manager == "windows" && scope == "user" && explicit_manager);
        }
        #[cfg(target_os = "linux")]
        {
            let _ = (self, scope, explicit_manager);
            return manager == "systemd"
                && sd_notify::booted().unwrap_or(false)
                && std::env::var_os("INVOCATION_ID").is_some()
                && std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|groups| {
                    let expected = format!("{name}.service");
                    groups
                        .lines()
                        .any(|line| line.split('/').any(|component| component == expected))
                });
        }
        #[cfg(target_os = "macos")]
        {
            let _ = (self, name, scope);
            return manager == "launchctl"
                && explicit_manager
                && (std::env::var_os("XPC_SERVICE_NAME").is_some()
                    || unsafe { libc::getppid() } == 1);
        }
        #[allow(unreachable_code)]
        {
            let _ = (self, manager, name, scope, explicit_manager);
            false
        }
    }

    pub fn request(&self) {
        self.requested.store(true, Ordering::Release);
    }

    pub fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    pub fn running(&self) -> RunResult {
        #[cfg(windows)]
        if let Some(handle) = self.status {
            windows::running(handle)?;
        }
        Ok(())
    }

    pub async fn wait(&self, control: &Control) {
        loop {
            if self.requested() || control.stop_path().is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        #[cfg(windows)]
        if let Some(handle) = self.status
            && let Err(error) = windows::stopping(handle)
        {
            eprintln!("could not report STOP_PENDING to the SCM: {error}");
        }
    }
}

/// Route service output to a process-specific log for the lifetime of the service.
pub fn redirect_logs(directory: &Path) -> io::Result<LogGuard> {
    logging::start(directory)
}

pub fn supervise(
    scm_name: Option<String>,
    run: impl FnOnce(Shutdown) -> RunResult + Send + 'static,
) -> RunResult {
    if let Some(name) = scm_name {
        #[cfg(windows)]
        return windows::dispatch(name, run);
        #[cfg(not(windows))]
        return Err(format!("Windows SCM service {name} requires Windows").into());
    }
    let shutdown = Shutdown::default();
    let signal = shutdown.clone();
    ctrlc::set_handler(move || signal.request())?;
    run(shutdown)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Instance {
    pub generation: String,
    pub pid: u32,
    pub endpoint: Option<String>,
}

pub struct Control {
    directory: PathBuf,
    _generation_file: tempfile::NamedTempFile,
    instance: Instance,
}

impl Control {
    /// Call while holding the writer lease. A new process retires any
    /// remaining readiness record from an abrupt prior exit.
    pub fn create(directory: &Path) -> io::Result<Self> {
        let file = tempfile::Builder::new()
            .prefix("instance-")
            .tempfile_in(directory)?;
        let generation = file
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let control = Self {
            directory: directory.to_path_buf(),
            _generation_file: file,
            instance: Instance {
                generation,
                pid: std::process::id(),
                endpoint: None,
            },
        };
        control.write()?;
        Ok(control)
    }

    pub fn mark_ready(&mut self, endpoint: String) -> io::Result<()> {
        self.instance.endpoint = Some(endpoint);
        self.write()
    }

    fn write(&self) -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(file.as_file_mut(), &self.instance)?;
        file.persist(self.directory.join("instance.json"))
            .map_err(|error| error.error)?;
        Ok(())
    }

    fn stop_path(&self) -> PathBuf {
        self.directory
            .join(format!("{}.stop", self.instance.generation))
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.directory.join("instance.json"));
        let _ = fs::remove_file(self.stop_path());
    }
}

pub fn instance(directory: &Path) -> io::Result<Instance> {
    let record: Instance =
        serde_json::from_reader(fs::File::open(directory.join("instance.json"))?)?;
    if !record.generation.starts_with("instance-")
        || !record
            .generation
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid instance generation",
        ));
    }
    Ok(record)
}

/// Task Scheduler has no graceful console stop command. Scope this request
/// to the process generation in the current state directory.
pub fn request_stop(directory: &Path) -> io::Result<()> {
    let record = instance(directory)?;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(format!("{}.stop", record.generation)))?;
    Ok(())
}
