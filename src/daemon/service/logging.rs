//! Bounded, persistent service diagnostics.
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use rolling_file::{BasicRollingFileAppender, RollingConditionBasic};

const FILE_LIMIT: u64 = 4 * 1024 * 1024;
const DIRECTORY_LIMIT: u64 = 64 * 1024 * 1024;
const FILE_COUNT_LIMIT: usize = 128;

pub struct Log {
    file: BasicRollingFileAppender,
    path: PathBuf,
    size: u64,
    _lease: fs::File,
    lease_path: PathBuf,
    last_prune: Instant,
}

impl Log {
    pub fn open(directory: &Path, privileged: bool) -> io::Result<Self> {
        #[cfg(windows)]
        if privileged {
            super::windows_security::validate_privileged_directory(directory)?;
        }
        #[cfg(not(windows))]
        let _ = privileged;
        let mut directories = fs::DirBuilder::new();
        directories.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directories.mode(0o700);
        }
        directories.create(directory)?;
        let pid = std::process::id();
        let path = directory.join(format!("service.{pid}.log"));
        let lease_path = directory.join(format!("service.{pid}.lock"));
        let lease = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lease_path)?;
        lease.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => {
                io::Error::new(io::ErrorKind::WouldBlock, "process log is already in use")
            }
            fs::TryLockError::Error(error) => error,
        })?;
        let size = fs::metadata(&path).map_or(0, |metadata| metadata.len());
        let file = BasicRollingFileAppender::new(
            &path,
            RollingConditionBasic::new().max_size(FILE_LIMIT),
            1,
        )?;
        let log = Self {
            file,
            path,
            size,
            _lease: lease,
            lease_path,
            last_prune: Instant::now(),
        };
        prune(directory, &log.path)?;
        Ok(log)
    }

    pub fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            // Rotate explicitly so a filesystem error is reported instead of
            // allowing the appender to continue past the size limit.
            if self.size >= FILE_LIMIT {
                self.file.rollover()?;
                self.size = 0;
            }
            let room = FILE_LIMIT - self.size;
            let take = data.len().min(room as usize);
            self.file.write_all(&data[..take])?;
            self.size += take as u64;
            data = &data[take..];
        }
        self.file.flush()?;
        if self.last_prune.elapsed() >= Duration::from_secs(10) {
            prune(self.path.parent().expect("log path has parent"), &self.path)?;
            self.last_prune = Instant::now();
        }
        Ok(())
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        // A PID cannot be reused until this process exits. The lock remains
        // held until after this unlink, so another cleaner skips this log.
        let _ = fs::remove_file(&self.lease_path);
    }
}

fn log_pid(name: &str) -> Option<&str> {
    // Existing installations used <pid>.log; continue pruning those without
    // treating the separate cli.<pid> and tui.<pid> files as service logs.
    let name = name.strip_prefix("service.").unwrap_or(name);
    let stem = name
        .strip_suffix(".log")
        .or_else(|| name.strip_suffix(".log.1"))?;
    (!stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit())).then_some(stem)
}

fn prune(directory: &Path, active: &Path) -> io::Result<()> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if log_pid(&entry.file_name().to_string_lossy()).is_none() {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        if !metadata.file_type().is_file() {
            continue;
        }
        files.push((
            entry.path(),
            metadata.len(),
            metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        ));
    }
    files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    let mut count = files.len();
    let mut size: u64 = files.iter().map(|entry| entry.1).sum();
    for (path, bytes, _) in files {
        if count <= FILE_COUNT_LIMIT && size <= DIRECTORY_LIMIT {
            break;
        }
        if path == active {
            continue;
        }
        let name = path
            .file_name()
            .expect("directory entry has a name")
            .to_string_lossy();
        let pid = log_pid(&name).expect("filtered log name");
        let active_pid = active
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(log_pid);
        let prefix = if name.starts_with("service.") {
            "service."
        } else {
            ""
        };
        let lease_path = directory.join(format!("{prefix}{pid}.lock"));
        let lease = if active_pid == Some(pid) {
            None // This process owns the lease; its rotated copy can be pruned.
        } else {
            let lease = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lease_path)?;
            match lease.try_lock() {
                Ok(()) => Some(lease),
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
        };
        match fs::remove_file(&path) {
            Ok(()) => {
                count -= 1;
                size = size.saturating_sub(bytes);
            }
            // A different process may still have its log open on Windows.
            // Keep looking and retry this file on the next pass.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                ) => {}
            Err(error) => return Err(error),
        }
        if lease.is_some()
            && !directory.join(format!("{prefix}{pid}.log")).exists()
            && !directory.join(format!("{prefix}{pid}.log.1")).exists()
        {
            let _ = fs::remove_file(lease_path);
        }
    }
    Ok(())
}

/// Owns the redirected output handle and terminates the sampler on shutdown.
pub struct LogGuard {
    writer: Option<os_pipe::PipeWriter>,
    redirect: Option<RedirectGuard>,
    output: Option<thread::JoinHandle<()>>,
    output_done: std::sync::mpsc::Receiver<()>,
    stop: Arc<AtomicBool>,
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.redirect.take());
        drop(self.writer.take());
        // A child may have inherited an output handle. Never block service
        // shutdown indefinitely, but normally wait until the pipe is drained.
        if self
            .output_done
            .recv_timeout(Duration::from_secs(2))
            .is_ok()
            && let Some(output) = self.output.take()
        {
            let _ = output.join();
        }
    }
}

pub fn start(directory: &Path, privileged: bool) -> io::Result<LogGuard> {
    let log = Arc::new(Mutex::new(Log::open(directory, privileged)?));
    let (mut reader, writer) = os_pipe::pipe()?;
    let redirect = redirect(&writer)?;
    let output_log = Arc::clone(&log);
    let (done, output_done) = std::sync::mpsc::channel();
    let output = thread::Builder::new()
        .name("service-log-output".into())
        .spawn(move || {
            let mut buffer = [0u8; 8192];
            while let Ok(count) = reader.read(&mut buffer) {
                if count == 0 {
                    break;
                }
                if let Ok(mut log) = output_log.lock() {
                    let _ = log.write(&buffer[..count]);
                }
            }
            let _ = done.send(());
        })?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    thread::Builder::new()
        .name("service-cpu-sampler".into())
        .spawn(move || {
            let mut prior = cpu_time::ProcessTime::try_now()
                .ok()
                .map(|value| value.as_duration());
            let mut clock = Instant::now();
            while !stopped.load(Ordering::Acquire) {
                thread::sleep(Duration::from_secs(5));
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let now = Instant::now();
                let current = cpu_time::ProcessTime::try_now().map(|value| value.as_duration());
                if let (Some(previous), Ok(current)) = (prior, current) {
                    let seconds = current.saturating_sub(previous).as_secs_f64();
                    let wall = now.duration_since(clock).as_secs_f64();
                    let line = format!(
                        "{} cpu_percent_one_core={:.2} cpu_seconds={:.3} interval_seconds={:.3}\n",
                        chrono::Utc::now().to_rfc3339(),
                        100.0 * seconds / wall,
                        seconds,
                        wall
                    );
                    if let Ok(mut log) = log.lock() {
                        let _ = log.write(line.as_bytes());
                    }
                    prior = Some(current);
                } else {
                    prior = cpu_time::ProcessTime::try_now()
                        .ok()
                        .map(|value| value.as_duration());
                }
                clock = now;
            }
        })?;
    Ok(LogGuard {
        writer: Some(writer),
        redirect: Some(redirect),
        output: Some(output),
        output_done,
        stop,
    })
}

#[cfg(windows)]
fn redirect(writer: &os_pipe::PipeWriter) -> io::Result<RedirectGuard> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
        Threading::{BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass},
    };
    let saved = RedirectGuard {
        // SAFETY: these APIs read the process standard-handle table.
        stdout: unsafe { GetStdHandle(STD_OUTPUT_HANDLE) },
        stderr: unsafe { GetStdHandle(STD_ERROR_HANDLE) },
    };
    unsafe {
        if SetStdHandle(STD_ERROR_HANDLE, writer.as_raw_handle()) == 0
            || SetStdHandle(STD_OUTPUT_HANDLE, writer.as_raw_handle()) == 0
            || SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(saved)
}

#[cfg(windows)]
struct RedirectGuard {
    stdout: windows_sys::Win32::Foundation::HANDLE,
    stderr: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for RedirectGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console::{
            STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        // SAFETY: restore the values previously returned by GetStdHandle.
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, self.stdout);
            SetStdHandle(STD_ERROR_HANDLE, self.stderr);
        }
    }
}

#[cfg(unix)]
fn redirect(writer: &os_pipe::PipeWriter) -> io::Result<RedirectGuard> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    fn duplicate(fd: i32) -> io::Result<OwnedFd> {
        // SAFETY: dup creates an independently owned descriptor on success.
        let copy = unsafe { libc::dup(fd) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(copy) })
    }
    let saved = RedirectGuard {
        stdout: duplicate(libc::STDOUT_FILENO)?,
        stderr: duplicate(libc::STDERR_FILENO)?,
    };
    // SAFETY: all descriptors remain alive for the duration of dup2.
    unsafe {
        if libc::dup2(writer.as_raw_fd(), libc::STDOUT_FILENO) < 0
            || libc::dup2(writer.as_raw_fd(), libc::STDERR_FILENO) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(saved)
}

#[cfg(unix)]
struct RedirectGuard {
    stdout: std::os::fd::OwnedFd,
    stderr: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl Drop for RedirectGuard {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: saved descriptors are owned by this guard and still open.
        unsafe {
            libc::dup2(self.stdout.as_raw_fd(), libc::STDOUT_FILENO);
            libc::dup2(self.stderr.as_raw_fd(), libc::STDERR_FILENO);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn privileged_log_rejects_user_writable_directory() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            Log::open(directory.path(), true).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(
            !directory
                .path()
                .join(format!("service.{}.log", std::process::id()))
                .exists()
        );
    }

    #[test]
    fn shutdown_drains_redirected_output() {
        const CHILD: &str = "ZDIRSTAT_LOG_DRAIN_TEST_DIR";
        if let Some(directory) = std::env::var_os(CHILD) {
            let guard = start(Path::new(&directory), false).unwrap();
            eprintln!("service-log-final-marker");
            drop(guard);
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::service::logging::tests::shutdown_drains_redirected_output",
                "--nocapture",
            ])
            .env(CHILD, directory.path())
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(child.wait_with_output().unwrap().status.success());
        let contents =
            fs::read_to_string(directory.path().join(format!("service.{pid}.log"))).unwrap();
        assert!(contents.contains("service-log-final-marker"));
    }

    #[test]
    fn rotation_keeps_one_previous_copy_and_caps_each_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = Log::open(dir.path(), false).unwrap();
        let block = vec![b'a'; FILE_LIMIT as usize];
        log.write(&block).unwrap();
        log.write(&block).unwrap();
        log.write(b"new").unwrap();
        let current = fs::read(&log.path).unwrap();
        let previous = fs::read(format!("{}.1", log.path.display())).unwrap();
        assert_eq!(current, b"new");
        assert_eq!(previous, block);
        assert_eq!(
            fs::read_dir(dir.path())
                .unwrap()
                .filter(
                    |entry| log_pid(&entry.as_ref().unwrap().file_name().to_string_lossy())
                        .is_some()
                )
                .count(),
            2
        );
    }

    #[test]
    fn retention_removes_oldest_logs_but_preserves_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        for index in 0..130 {
            let path = dir.path().join(format!("service.{index}.log"));
            let file = fs::File::create(path).unwrap();
            file.set_modified(base + Duration::from_secs(index))
                .unwrap();
        }
        fs::write(dir.path().join("keep.txt"), "keep").unwrap();
        fs::write(dir.path().join("cli.1.log"), "keep").unwrap();
        fs::write(dir.path().join("tui.2.log"), "keep").unwrap();
        prune(dir.path(), &dir.path().join("service.129.log")).unwrap();
        assert!(!dir.path().join("service.0.log").exists());
        assert!(!dir.path().join("service.1.log").exists());
        assert!(dir.path().join("service.2.log").exists());
        assert!(dir.path().join("keep.txt").exists());
        assert!(dir.path().join("cli.1.log").exists());
        assert!(dir.path().join("tui.2.log").exists());
        assert_eq!(
            fs::read_dir(dir.path())
                .unwrap()
                .filter(
                    |entry| log_pid(&entry.as_ref().unwrap().file_name().to_string_lossy())
                        .is_some()
                )
                .count(),
            128
        );
    }

    #[test]
    fn retention_enforces_total_size_even_below_file_count_limit() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..3 {
            let file = fs::File::create(dir.path().join(format!("service.{index}.log"))).unwrap();
            file.set_len(32 * 1024 * 1024).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + index))
                .unwrap();
        }
        prune(dir.path(), &dir.path().join("service.2.log")).unwrap();
        assert!(!dir.path().join("service.0.log").exists());
        assert!(dir.path().join("service.1.log").exists());
        assert!(dir.path().join("service.2.log").exists());
    }

    #[test]
    fn retention_includes_legacy_pid_logs() {
        let directory = tempfile::tempdir().unwrap();
        let legacy = directory.path().join("7.log");
        fs::File::create(&legacy)
            .unwrap()
            .set_len(DIRECTORY_LIMIT + 1)
            .unwrap();
        prune(directory.path(), &directory.path().join("service.8.log")).unwrap();
        assert!(!legacy.exists());
        assert_eq!(log_pid("7.log.1"), Some("7"));
        assert_eq!(log_pid("cli.7.log"), None);
    }

    #[test]
    fn retention_does_not_unlink_another_active_process_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::open(dir.path(), false).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&log.path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
            .unwrap();
        for index in 100_000..100_128 {
            let file = fs::File::create(dir.path().join(format!("service.{index}.log"))).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + index))
                .unwrap();
        }
        prune(dir.path(), &dir.path().join("unrelated.log")).unwrap();
        assert!(log.path.exists(), "an active log must stay linked");
        assert!(!dir.path().join("service.100000.log").exists());
    }
}
