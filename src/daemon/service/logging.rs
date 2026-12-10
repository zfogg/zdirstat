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
}

impl Log {
    pub fn open(directory: &Path) -> io::Result<Self> {
        #[cfg(windows)]
        if crate::util::elevation::is_elevated()? {
            super::windows_security::validate_privileged_directory(directory)?;
        }
        let mut directories = fs::DirBuilder::new();
        directories.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directories.mode(0o700);
        }
        directories.create(directory)?;
        let pid = std::process::id();
        let path = directory.join(format!("{pid}.log"));
        let lease_path = directory.join(format!("{pid}.lock"));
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
        prune(self.path.parent().expect("log path has parent"), &self.path)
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
        let lease_path = directory.join(format!("{pid}.lock"));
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
            && !directory.join(format!("{pid}.log")).exists()
            && !directory.join(format!("{pid}.log.1")).exists()
        {
            let _ = fs::remove_file(lease_path);
        }
    }
    Ok(())
}

/// Owns the redirected output handle and terminates the sampler on shutdown.
pub struct LogGuard {
    _writer: os_pipe::PipeWriter,
    stop: Arc<AtomicBool>,
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

pub fn start(directory: &Path) -> io::Result<LogGuard> {
    let log = Arc::new(Mutex::new(Log::open(directory)?));
    let (mut reader, writer) = os_pipe::pipe()?;
    redirect(&writer)?;
    let output_log = Arc::clone(&log);
    thread::Builder::new()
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
        _writer: writer,
        stop,
    })
}

#[cfg(windows)]
fn redirect(writer: &os_pipe::PipeWriter) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{
        Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
        Threading::{BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass},
    };
    // The guard keeps this handle open while the service runs.
    unsafe {
        if SetStdHandle(STD_ERROR_HANDLE, writer.as_raw_handle()) == 0
            || SetStdHandle(STD_OUTPUT_HANDLE, writer.as_raw_handle()) == 0
            || SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_one_previous_copy_and_caps_each_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = Log::open(dir.path()).unwrap();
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
            let path = dir.path().join(format!("{index}.log"));
            let file = fs::File::create(path).unwrap();
            file.set_modified(base + Duration::from_secs(index))
                .unwrap();
        }
        fs::write(dir.path().join("keep.txt"), "keep").unwrap();
        prune(dir.path(), &dir.path().join("129.log")).unwrap();
        assert!(!dir.path().join("0.log").exists());
        assert!(!dir.path().join("1.log").exists());
        assert!(dir.path().join("2.log").exists());
        assert!(dir.path().join("keep.txt").exists());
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
            let file = fs::File::create(dir.path().join(format!("{index}.log"))).unwrap();
            file.set_len(32 * 1024 * 1024).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + index))
                .unwrap();
        }
        prune(dir.path(), &dir.path().join("2.log")).unwrap();
        assert!(!dir.path().join("0.log").exists());
        assert!(dir.path().join("1.log").exists());
        assert!(dir.path().join("2.log").exists());
    }

    #[test]
    fn retention_does_not_unlink_another_active_process_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::open(dir.path()).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&log.path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
            .unwrap();
        for index in 100_000..100_128 {
            let file = fs::File::create(dir.path().join(format!("{index}.log"))).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + index))
                .unwrap();
        }
        prune(dir.path(), &dir.path().join("unrelated.log")).unwrap();
        assert!(log.path.exists(), "an active log must stay linked");
        assert!(!dir.path().join("100000.log").exists());
    }
}

#[cfg(unix)]
fn redirect(writer: &os_pipe::PipeWriter) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    unsafe {
        if libc::dup2(writer.as_raw_fd(), libc::STDOUT_FILENO) < 0
            || libc::dup2(writer.as_raw_fd(), libc::STDERR_FILENO) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
