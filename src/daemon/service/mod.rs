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

#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_cpu;
#[cfg(windows)]
pub use windows_cpu::limit_cpu;

pub type RunError = Box<dyn std::error::Error + Send + Sync>;
pub type RunResult = Result<(), RunError>;

#[derive(Clone, Default)]
pub struct Shutdown {
    requested: Arc<AtomicBool>,
    #[cfg(windows)]
    status: Option<windows_service::service_control_handler::ServiceStatusHandle>,
}

impl Shutdown {
    #[cfg(windows)]
    pub fn is_windows_managed(&self, managed_user: bool) -> bool {
        self.status.is_some() || managed_user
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
pub fn redirect_logs(directory: &Path) -> io::Result<fs::File> {
    #[cfg(windows)]
    {
        windows::redirect_logs(directory)
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        fs::create_dir_all(directory)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join(format!("service.{}.log", std::process::id())))?;
        // SAFETY: the file descriptor remains open while dup2 duplicates it.
        if unsafe { libc::dup2(file.as_raw_fd(), libc::STDOUT_FILENO) } < 0
            || unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }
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
